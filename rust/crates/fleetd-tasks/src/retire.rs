//! A room goes only when nothing in it can be lost. [`snapshot`] reads the room whole: it must be a linked worktree of
//! this repository at a managed place, on no git operation, with no lock but the one its caller's lease names, a clean
//! index and tree, no submodule, LFS or content filter, and no ignored file but a regenerable cache; every commit its
//! private HEAD reflog and ORIG_HEAD name is a root, and every resolve-undo blob; the trunk's own need no pin. A commit only FETCH_HEAD names is a root
//! unless a branch or a remote's branch here points at it: a plain `git fetch` lists every branch the remote has, and
//! those commits are the repository's, not the room's. Any answer that does not read keeps the room (UNKNOWN is never
//! clean). [`retire`] then writes a durable intent beneath the state root, pins every root the trunk does not hold under `work.gc_rescue_namespace` in one ref transaction, reads the room again and checks the pins, lets the
//! caller check its custody once more, removes the checkout with git's own unforced `worktree remove`, and writes the
//! completion receipt. Branches, the common store and the pins stay; a room that fails any step is kept with the reason
//! and the command that inspects it.

use crate::git::{Git, How};
use crate::settings::Settings;
use crate::vcs::shlex_join;
use fleetd_infra::crypto::{hex_encode, random_bytes, sha256_hex};
use fleetd_infra::filecache::FileStamp;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use fleetd_infra::crypto::is_lower_hex;
use crate::gitread::oid;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

pub(crate) const ADMIN_PLAIN: [&str; 4] = ["COMMIT_EDITMSG", "FETCH_HEAD", "MERGE_RR", "FAB_REFUSAL_WHY"];
pub(crate) const ADMIN_FIXED: [&str; 8] = ["HEAD", "index", "gitdir", "commondir", "logs", "ORIG_HEAD", "refs", "config.worktree"];
/// Leftovers git never clears after a merge or a rebase that ended (the operation itself is board::OP_MARKERS):
/// AUTO_MERGE names a tree and REBASE_HEAD a commit, so each is pinned at removal and neither keeps a room.
/// CLAUDE_BASE is the commit the Claude harness cut a subagent's room from.
const ADMIN_PINNED: [&str; 3] = ["AUTO_MERGE", "REBASE_HEAD", "CLAUDE_BASE"];
/// Those of [`ADMIN_PINNED`] that hold one commit id: each is a root of its room.
pub(crate) const ADMIN_COMMITS: [&str; 2] = ["REBASE_HEAD", "CLAUDE_BASE"];
/// Disposable per-worktree cache files written into a linked worktree's private admin dir by fleet tools
/// (`fleetd-infra::twice`'s `twice-index-v<n>.bin` and its `StagedReplace` `.<pid>.<hex>.tmp` sibling).
/// Removed automatically with the admin dir on `git worktree remove`.
pub(crate) fn is_admin_cache(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("twice-index-v") else { return false };
    let Some((ver, tail)) = rest.split_once(".bin") else { return false };
    if ver.is_empty() || !ver.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    if tail.is_empty() {
        return true;
    }
    // StagedReplace::create writes `<name>.<pid>.<32hex>.tmp`.
    let Some(tmp) = tail.strip_prefix('.').and_then(|s| s.strip_suffix(".tmp")) else { return false };
    let Some((pid, hex)) = tmp.split_once('.') else { return false };
    !pid.is_empty()
        && pid.bytes().all(|b| b.is_ascii_digit())
        && !hex.is_empty()
        && hex.bytes().all(|b| b.is_ascii_hexdigit())
}
pub(crate) const STORE_LOCKS: [&str; 5] = ["index.lock", "HEAD.lock", "config.lock", "packed-refs.lock", "shallow.lock"];

/// Whether `name` is one of Git's own `O_CREAT|O_EXCL` dot-locks in a worktree admin dir (Git holds no flock/fcntl on them,
/// so their presence alone means a git write is in flight or died mid-write).
fn is_git_admin_lock(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".lock") else { return false };
    STORE_LOCKS.contains(&name)
        || ADMIN_FIXED.contains(&stem)
        || ADMIN_PLAIN.contains(&stem)
        || ADMIN_PINNED.contains(&stem)
        || stem == "locked"
        || crate::board::OP_MARKERS.iter().any(|(m, _)| *m == stem)
}
const SPARSE_KEYS: [&str; 3] = ["core.sparsecheckout", "core.sparsecheckoutcone", "index.sparse"];
const SCHEMA: u64 = 1;

#[derive(Debug)]
pub enum Keep {
    Refused(&'static str, String),
    Unknown(String),
}

impl Keep {
    pub fn code(&self) -> &'static str {
        match self {
            Keep::Refused(code, _) => code,
            Keep::Unknown(_) => "observation",
        }
    }

    pub fn why(&self) -> &str {
        match self {
            Keep::Refused(_, why) | Keep::Unknown(why) => why,
        }
    }

    /// Whether a live process (or a pane bound to it) is in the room: the one reason that keeps a FOLDER and not the claim
    /// over it — the process is the room's to finish in, and gc or `release --old` takes it once that process is gone.
    pub fn is_live_work(&self) -> bool {
        matches!(self, Keep::Refused("live-work", _))
    }
}

/// One look at the pane host's panes, or why they did not read (`fleetd_seats::duty::pane_census`, the reading `fleet harness
/// worktree-panes` answers): asked at each proof a remover of rooms makes, never kept between two.
pub type Panes<'a> = &'a dyn Fn() -> Result<fleetd_seats::host::PaneCensus, String>;

impl From<String> for Keep {
    fn from(why: String) -> Keep {
        Keep::Unknown(why)
    }
}

const OBSERVATION_ENV: [(&str, &str); 3] = [("GIT_CONFIG_NOSYSTEM", "1"), ("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_ATTR_NOSYSTEM", "1")];

fn unknown<T>(why: impl Into<String>) -> Result<T, Keep> {
    Err(Keep::Unknown(why.into()))
}

/// Content git does not hold in the room's own commits (a submodule, LFS objects, a content filter): a standing reason to
/// keep the room, not a reading that failed.
fn nested<T>(why: &str) -> Result<T, Keep> {
    Err(Keep::Refused("nested-material", why.to_owned()))
}

fn io(e: std::io::Error) -> Keep {
    Keep::Unknown(crate::text::strerror(&e))
}

/// One retirement's reading tools: the settings, the state root the intent journal lives beneath, and git under the
/// observation bound (`work.proposal_git_timeout_s`).
pub struct Cx<'a> {
    pub st: &'a Settings,
    pub state: &'a Path,
    pub git: Git,
}

impl<'a> Cx<'a> {
    pub fn new(st: &'a Settings, state: &'a Path) -> Cx<'a> {
        Cx { st, state, git: Git { timeout: st.retire.git_timeout } }
    }

    fn read(&self, cwd: &Path, args: &[&str], stdin: Option<&[u8]>, missing: bool) -> Result<Option<String>, Keep> {
        self.read_with_session(None, cwd, args, stdin, missing)
    }

    fn read_with_session(
        &self,
        session: Option<&crate::gitfiles::Session>,
        cwd: &Path,
        args: &[&str],
        stdin: Option<&[u8]>,
        missing: bool,
    ) -> Result<Option<String>, Keep> {
        let bound = self.st.retire.output_bytes;
        if stdin.is_some_and(|s| s.len() as u64 > bound && !index_sized(args)) {
            return unknown(format!("{} input allowance exhausted (work.proposal_output_bytes)", args[0]));
        }
        let how = How { stdin, raw: true, read: true, unset: &crate::vcs::SELECTION_ENV, env: &OBSERVATION_ENV };
        let ran = if !crate::git::has_git_bin_override() && stdin.is_none() {
            let from_session = session.and_then(|s| s.answer(args, how).or_else(|| s.answer_config_get(args, how)));
            from_session
                .or_else(|| crate::gitfiles::answer(cwd, args, how, self.st.board.git_file_bytes))
                .or_else(|| crate::gitfiles::answer_config_get(cwd, args, how, self.st.board.git_file_bytes))
                .unwrap_or_else(|| self.git.call_exec(cwd, args, how))
        } else {
            self.git.call_exec(cwd, args, how)
        };
        if ran.code == 1 && missing {
            return Ok(None);
        }
        if !ran.ok() {
            return unknown(if ran.err.is_empty() { format!("local Git read failed: {}", args[0]) } else { ran.err });
        }
        if !ran.err.is_empty() {
            return unknown(format!("local Git observation diagnostics: {}", ran.err));
        }
        if ran.out.len() as u64 > bound && !index_sized(args) {
            return unknown(format!("{} output truncated (work.proposal_output_bytes)", args[0]));
        }
        Ok(Some(ran.out))
    }

    fn text(&self, cwd: &Path, args: &[&str]) -> Result<String, Keep> {
        Ok(self.read(cwd, args, None, false)?.unwrap_or_default())
    }
}

/// A read with one record per tracked file (the index's names and attributes), which draws the index's own bound.
fn index_sized(args: &[&str]) -> bool {
    let words: Vec<&str> = args.iter().copied().filter(|a| !a.starts_with("--git-dir=")).collect();
    words.first() == Some(&"check-attr")
        || (words.first() == Some(&"ls-files") && !words.contains(&"--others"))
        || words.get(..2) == Some(&["sparse-checkout", "check-rules"][..])
}

pub fn read_small(path: &Path, limit: u64, single_link: bool) -> std::io::Result<Vec<u8>> {
    let file = fleetd_infra::fs::open_no_follow(path, OpenOptions::new().read(true), true)?;
    let meta = file.metadata()?;
    if !meta.is_file() || (single_link && meta.nlink() != 1) {
        let kind = if single_link { "an unaliased regular file" } else { "a regular file" };
        let name = path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
        return Err(std::io::Error::other(format!("{name} is not {kind}")));
    }
    let mut data = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut data)?;
    if data.len() as u64 > limit {
        return Err(std::io::Error::other("metadata file too large"));
    }
    Ok(data)
}

fn small(path: &Path, limit: u64) -> Result<Option<Vec<u8>>, Keep> {
    match read_small(path, limit, false) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => unknown(format!("{}: {}", path.display(), crate::text::strerror(&e))),
    }
}

/// The kind of a room elsewhere, which `fab work gc` admits by its own rules (`workgc` `kind_admits`) and no other caller names.
pub const ELSEWHERE: &str = "elsewhere";

pub fn kind(root: &Path, path: &Path) -> Option<&'static str> {
    let rooms = PathBuf::from(format!("{}-wt", root.display()));
    let parent = path.parent()?;
    if parent == rooms {
        Some("lane")
    } else if parent == rooms.join(crate::peek::AREA) {
        Some("peek")
    } else {
        None
    }
}

/// One room lifecycle beside the lane and the peek: one that registers worktrees of its own and removes them itself, so no other pass collects them by kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lifecycle {
    pub name: &'static str,
    /// The directory the lifecycle's rooms sit in (its real path when it resolves).
    pub area: PathBuf,
}

impl Lifecycle {
    fn new(name: &'static str, area: PathBuf) -> Lifecycle {
        Lifecycle { name, area: std::fs::canonicalize(&area).unwrap_or(area) }
    }

    /// Whether `room` is one of this lifecycle's rooms.
    pub fn holds(&self, room: &Path) -> bool {
        room.parent().is_some_and(|p| p == self.area)
    }
}

/// How long a room the Claude harness made for a subagent sits unmoved before the gc takes it: a day, since a parent may
/// wake a finished agent again and its folder must still be there.
pub const HARNESS_IDLE_S: i64 = 86_400;

/// Whether `room` is one the Claude harness cut for a subagent of `root`.
pub fn harness_room(root: &Path, room: &Path) -> bool {
    let area = root.join(".claude").join("worktrees");
    let area = std::fs::canonicalize(&area).unwrap_or(area);
    room.parent().is_some_and(|p| p == area)
}

pub const RELEASE_SCRATCH_KEY: &str = "release.follow.scratch";

/// Every room lifecycle beside the lane and the peek, for `root`'s registry in the fleet whose global dir is `global`,
/// each area read under `env` (the process environment in a pass; a test hands its own).
pub fn lifecycles(root: &Path, global: &Path, env: &dyn Fn(&str) -> Option<String>) -> Vec<Lifecycle> {
    let set = |k: &str| env(k).filter(|v| !v.is_empty());
    let home = set("HOME");
    let tilde = |raw: &str| -> PathBuf {
        match (raw.strip_prefix('~'), home.as_deref()) {
            (Some(rest), Some(h)) if rest.is_empty() || rest.starts_with('/') => PathBuf::from(format!("{h}{rest}")),
            _ => PathBuf::from(raw),
        }
    };
    let rooms = PathBuf::from(format!("{}-wt", root.display()));
    let mut out = vec![
        // As in work::room, a parked seat owns its checkout even on a lane branch or detached HEAD.
        Lifecycle::new("seat", rooms.join("seats")),
        Lifecycle::new("landfast", rooms.join("landfast")),
    ];
    if let Some(scratch) = release_scratch(global, &tilde) {
        out.push(Lifecycle::new("release-follow", scratch));
    }
    out
}

fn release_scratch(global: &Path, tilde: &dyn Fn(&str) -> PathBuf) -> Option<PathBuf> {
    use fleetd_store::settings::{catalog::Catalog, products::Product};
    let (v, _) = Product::fleet(global, None, Catalog::shipped_fleet_arc()).lookup(RELEASE_SCRATCH_KEY, None)?;
    let raw: Value = serde_json::from_str(&fleetd_infra::pyjson::dumps(&v)).ok()?;
    let fleet = global.parent().unwrap_or(global);
    let text = raw.as_str()?.replace("{global}", &global.to_string_lossy()).replace("{fleet}", &fleet.to_string_lossy());
    (!text.is_empty()).then(|| tilde(&text))
}

/// Which lifecycle owns `room` of `root`'s registry: [`kind`]'s lane and peek first, then `lifecycles`.
pub fn owner(root: &Path, room: &Path, lifecycles: &[Lifecycle]) -> Option<&'static str> {
    kind(root, room).or_else(|| lifecycles.iter().find(|l| l.holds(room)).map(|l| l.name))
}

pub fn absent(path: &Path) -> bool {
    matches!(std::fs::symlink_metadata(path), Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory))
}

fn real(path: &Path) -> Result<PathBuf, Keep> {
    std::fs::canonicalize(path).map_err(|e| Keep::Unknown(format!("{}: {}", path.display(), crate::text::strerror(&e))))
}

/// What a retirement asks of one room: its owner, whether its checkout is already gone (a phantom record), and the
/// lease lock an explicit release may lift.
pub struct Want<'a> {
    pub kind: &'static str,
    pub phantom: bool,
    pub lease_lock: Option<&'a str>,
}

/// One room read whole: what removing it may lose, and what must not have moved before it goes.
#[derive(Clone, Debug, PartialEq)]
pub struct Snap {
    pub path: PathBuf,
    pub name: String,
    pub admin: PathBuf,
    pub common: PathBuf,
    pub phantom: bool,
    pub head: String,
    pub branch: Option<String>,
    pub roots: Vec<String>,
    pub blob_roots: Vec<String>,
    /// The tree AUTO_MERGE names, when the store still holds it.
    pub tree_roots: Vec<String>,
    /// Commits only the room's FETCH_HEAD names. Each is the repository's while a branch points at it ([`unheld`]).
    pub fetched: Vec<String>,
    pub lease_lock: Option<(u64, u64, i64)>,
    /// Only an explicit, non-park work release sets this. Never serialized in the intent.
    pub(crate) superseded_by: Option<String>,
    /// The job outputs fetched into it, each with fabd's own copy of the same bytes.
    outputs: BTreeMap<String, String>,
    identity: Vec<Option<(u64, u64, u32)>>,
    digests: Vec<String>,
    intent_dir: PathBuf,
    extents: Vec<PathBuf>,
    namespace: String,
}

impl Snap {
    fn json(&self) -> Value {
        json!({"path": self.path, "name": self.name, "admin": self.admin, "common": self.common, "phantom": self.phantom,
            "head": self.head, "branch": self.branch, "roots": self.roots, "blob_roots": self.blob_roots, "tree_roots": self.tree_roots,
            "rescue_namespace": self.namespace, "digests": self.digests, "intent_directory": self.intent_dir,
            "outputs": crate::trash_release::outputs_by_job(&self.outputs)})
    }

    fn prefix(&self) -> String {
        format!("{}/{}/", self.namespace.trim_end_matches('/'), self.name)
    }

    fn pins(&self) -> Vec<(String, String)> {
        self.roots.iter().chain(&self.blob_roots).chain(&self.tree_roots).map(|tip| (format!("{}{tip}", self.prefix()), tip.clone())).collect()
    }
}

pub fn next_command(root: &Path, path: &Path, code: &str, snap: Option<&Snap>) -> String {
    let (r, p) = (root.to_string_lossy(), path.to_string_lossy());
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    match (code, snap) {
        ("dirty", _) => shlex_join(&["git", "-C", &p, "status", "--short", "--untracked-files=all"]),
        ("ignored-keepsake", _) => {
            shlex_join(&["git", "-C", &p, "ls-files", "--others", "--ignored", "--exclude-standard", "--directory"])
        }
        ("locked", _) if kind(root, path) == Some("lane") => {
            shlex_join(&["fab", "work", "release", &name, "--stale", "--repo", &r])
        }
        ("locked" | "release-lock" | "removal-attempted", _) => shlex_join(&["git", "-C", &r, "worktree", "list", "--porcelain"]),
        ("preservation-unknown" | "completion-receipt", Some(s)) => inspect(root, s),
        _ => shlex_join(&["fab", "work", "list", "--json", "--repo", &r]),
    }
}

fn inspect(root: &Path, snap: &Snap) -> String {
    shlex_join(&["git", "-C", &root.to_string_lossy(), "for-each-ref", "--format=%(refname) %(objectname) %(symref)", &snap.prefix()])
}

pub fn kept_line(root: &Path, path: &Path, keep: &Keep, snap: Option<&Snap>) -> String {
    format!("{} — kept; next: {}", keep.why(), next_command(root, path, keep.code(), snap))
}

pub fn lease_lock(admin: &Path, expected: Option<&str>, limit: u64) -> Result<Option<(u64, u64, i64)>, Keep> {
    let lock = admin.join("locked");
    let meta = match std::fs::symlink_metadata(&lock) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io(e)),
        Ok(m) => m,
    };
    let matches = expected.is_some_and(|want| {
        meta.is_file() && meta.nlink() == 1 && read_small(&lock, limit, true).is_ok_and(|b| b == format!("{want}\n").as_bytes())
    });
    if !matches {
        return Err(match expected {
            Some(_) => Keep::Refused("release-lock", "worktree is locked outside this release's lease; unrelated locks are kept".into()),
            None => Keep::Refused("locked", "worktree is locked; explicit typed release recovery capability required; GC never unlocks".into()),
        });
    }
    Ok(Some((meta.dev(), meta.ino(), meta.ctime() * 1_000_000_000 + meta.ctime_nsec())))
}

fn phantom_admin(cx: &Cx, common: &Path, path: &Path) -> Result<PathBuf, Keep> {
    let target = path.join(".git");
    let mut found = Vec::new();
    for (n, entry) in std::fs::read_dir(common.join("worktrees")).map_err(io)?.enumerate() {
        if n as u64 >= cx.st.retire.record_cap {
            return unknown("phantom admin inventory allowance exhausted");
        }
        let entry = entry.map_err(io)?;
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            return unknown("unsupported phantom admin alias/type");
        }
        let pointer = small(&entry.path().join("gitdir"), cx.st.retire.output_bytes)?.unwrap_or_default();
        if entry.path().join(String::from_utf8_lossy(&pointer).trim_end_matches(['\r', '\n'])) == target {
            found.push(entry.path());
        }
    }
    match found.as_slice() {
        [one] => Ok(one.clone()),
        _ => unknown("phantom administrative identity is UNKNOWN"),
    }
}

/// Where intents and receipts go: `<state root>/worktree-retirement/<sha256 of the common store>`.
pub(crate) fn intent_dir(cx: &Cx, common: &Path) -> PathBuf {
    cx.state.join(&cx.st.retire.intent_dir).join(sha256_hex(common.as_os_str().as_encoded_bytes()))
}

fn extents(cx: &Cx, path: &Path, admin: &Path, common: &Path, phantom: bool) -> Result<Vec<PathBuf>, Keep> {
    if phantom && !absent(path) {
        return unknown("phantom checkout revived or its absence is UNKNOWN");
    }
    let mut out = vec![if phantom { path.to_path_buf() } else { real(path)? }, real(admin)?];
    let journal = intent_dir(cx, common);
    let mut ancestor = journal.clone();
    while absent(&ancestor) {
        ancestor = ancestor.parent().map(Path::to_path_buf).ok_or_else(|| Keep::Unknown("intent storage has no ancestor".into()))?;
    }
    let resolved = real(&ancestor)?.join(journal.strip_prefix(&ancestor).unwrap_or(Path::new("")));
    for removed in out.clone() {
        for (label, kept) in [("common store", common), ("intent directory", resolved.as_path())] {
            if kept.starts_with(&removed) {
                return unknown(format!("retained {label} is inside a checkout/private-admin removal extent"));
            }
        }
    }
    out.push(resolved);
    Ok(out)
}

fn identity(path: &Path) -> Result<Option<(u64, u64, u32)>, Keep> {
    let m = std::fs::symlink_metadata(path).map_err(|e| Keep::Unknown(format!("{}: {}", path.display(), crate::text::strerror(&e))))?;
    Ok(Some((m.dev(), m.ino(), m.mode())))
}

fn nul_records<'s>(raw: &'s str, what: &str) -> Result<Vec<&'s str>, Keep> {
    if !raw.is_empty() && !raw.ends_with('\0') {
        return unknown(format!("truncated {what}"));
    }
    Ok(raw.split('\0').filter(|r| !r.is_empty()).collect())
}

fn clean_parts(name: &str) -> bool {
    !name.split('/').any(|p| p.is_empty() || p == "." || p == "..")
}

pub fn snapshot(cx: &Cx, root: &Path, path: &Path, want: &Want) -> Result<Snap, Keep> {
    let caps = &cx.st.retire;
    if kind(root, path).unwrap_or(ELSEWHERE) != want.kind {
        return unknown("not a linked worktree of this cleanup owner; report-only");
    }
    let unread = || Keep::Unknown("the repository's git directory does not read".into());
    let (_, root_common) = crate::vcs::common_of(root).ok_or_else(unread)?;
    let (admin, common) = if want.phantom {
        (phantom_admin(cx, &root_common, path)?, root_common.clone())
    } else {
        crate::vcs::common_of(path).ok_or_else(|| Keep::Unknown("the room's git directory does not read".into()))?
    };
    if common != root_common || admin == common {
        return unknown("not a linked worktree of the selected common store");
    }
    let extents = extents(cx, path, &admin, &common, want.phantom)?;
    if !want.phantom {
        if let Some(issue) = crate::board::checkout_issue(path, &common) {
            return unknown(issue);
        }
    }
    let git_dir = format!("--git-dir={}", admin.display());
    let here: &Path = if want.phantom { &admin } else { path };
    let session = (!want.phantom).then(|| crate::gitfiles::open_session(path, cx.st.board.git_file_bytes)).flatten();
    let read = |args: &[&str], stdin: Option<&[u8]>, missing: bool| -> Result<Option<String>, Keep> {
        let mut words: Vec<&str> = if want.phantom { vec![git_dir.as_str()] } else { Vec::new() };
        words.extend_from_slice(args);
        cx.read_with_session(session.as_ref(), here, &words, stdin, missing)
    };
    let text = |args: &[&str]| -> Result<String, Keep> { Ok(read(args, None, false)?.unwrap_or_default()) };
    let mut rev_args = vec!["rev-parse", "--path-format=absolute", "--git-common-dir", "--absolute-git-dir"];
    let mut expected = vec![common.clone(), admin.clone()];
    if !want.phantom {
        rev_args.push("--show-toplevel");
        expected.push(real(path)?);
    }
    let said = text(&rev_args)?;
    let rev_lines: Vec<&str> = said.strip_suffix('\n').unwrap_or(&said).split('\n').collect();
    if rev_lines.len() != expected.len()
        || rev_lines
            .iter()
            .zip(expected.iter())
            .any(|(line, exp)| !line.starts_with('/') || std::fs::canonicalize(line).ok().as_deref() != Some(exp.as_path()))
    {
        return unknown("native selected checkout identity changed or redirects away from its room");
    }
    let listed = session
        .as_ref()
        .and_then(|s| s.single_worktree_porcelain(path))
        .map(|out| crate::git::Ran { code: 0, out, err: String::new() })
        .unwrap_or_else(|| {
            cx.git.call(root, &["worktree", "list", "--porcelain", "-z"], How { raw: true, read: true, ..How::default() })
        });
    let records = crate::board::worktrees(&listed).map_err(Keep::Unknown)?;
    let mine: Vec<_> = records.iter().filter(|w| Path::new(&w.path) == path).collect();
    let [current] = mine.as_slice() else {
        return unknown("native linked-worktree membership is UNKNOWN");
    };
    let lock = lease_lock(&admin, want.lease_lock, caps.output_bytes)?;
    if current.locked != lock.is_some() || (lock.is_some() && Some(current.reason.as_str()) != want.lease_lock) {
        let code = if want.lease_lock.is_some() { "release-lock" } else { "locked" };
        return Err(Keep::Refused(code, "worktree lock changed during observation; no lock lifted".into()));
    }
    let rules = admin_entries(&admin, lock.is_some(), (!want.phantom).then_some(caps.output_bytes), lock_held)?;
    for (dir, allowed) in [("refs", None), ("logs", Some("HEAD"))] {
        match std::fs::symlink_metadata(admin.join(dir)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io(e)),
            Ok(m) if !m.is_dir() => return unknown(format!("unsupported per-worktree metadata alias: {dir}")),
            Ok(_) => {
                for entry in std::fs::read_dir(admin.join(dir)).map_err(io)? {
                    let entry = entry.map_err(io)?;
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    if Some(name.as_ref()) == allowed {
                        continue;
                    }
                    // Git creates empty `refs/worktree/` and `refs/bisect/` dirs in a worktree's private admin
                    // and leaves them behind once those refs are gone; an empty real dir holds no ref to lose.
                    if dir == "refs" && matches!(name.as_ref(), "worktree" | "bisect") {
                        let meta = std::fs::symlink_metadata(entry.path()).map_err(io)?;
                        if meta.is_dir() && std::fs::read_dir(entry.path()).map_err(io)?.next().is_none() {
                            continue;
                        }
                    }
                    return Err(Keep::Refused("admin-material", "unsupported per-worktree refs or reflogs".into()));
                }
            }
        }
    }
    for l in STORE_LOCKS {
        match std::fs::symlink_metadata(common.join(l)) {
            Ok(_) => return Err(Keep::Refused("git-lock", "common store has an active Git lock".into())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io(e)),
        }
    }
    let (config_bytes, sparse) = private_config(caps.output_bytes, &admin, rules.is_some(), &read)?;
    let head = text(&["rev-parse", "--verify", "HEAD^{commit}"])?.trim().to_owned();
    if !oid(&head) {
        return unknown("HEAD is not a full commit oid");
    }
    let branch = read(&["symbolic-ref", "--quiet", "HEAD"], None, true)?.map(|b| b.trim().to_owned());
    if let Some(b) = &branch {
        match std::fs::symlink_metadata(common.join(format!("{b}.lock"))) {
            Ok(_) => return Err(Keep::Refused("git-lock", "branch ref is locked".into())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io(e)),
        }
    }
    if current.head.as_deref() != Some(head.as_str()) || current.branch != branch {
        return unknown("native HEAD/branch identity changed while observing");
    }
    let index_cap = caps.index_entry_cap.saturating_mul(8192);
    let index_path = admin.join("index");
    let cached_index = (!crate::git::has_git_bin_override() && head.len() == 40)
        .then(|| load_parsed_index_cached(&index_path, index_cap, sparse, caps.index_entry_cap))
        .transpose()?
        .flatten();
    let owned_fallback;
    let (skipped, names, need_reuc, index_digest): (&[String], &[String], bool, Option<&str>) = match &cached_index {
        Some(cached) => (&cached.parsed.skipped, &cached.parsed.names, cached.parsed.has_reuc, Some(cached.digest.as_str())),
        None => {
            let staged = text(&["ls-files", "-v", "--stage", "-z"])?;
            let mut skipped = Vec::new();
            let mut names = Vec::new();
            for entry in nul_records(&staged, "index inventory")? {
                let Some((flag, rest)) = entry.split_at_checked(2) else {
                    return unknown("unsupported index flag: assume-unchanged/skip-worktree or unmerged entry");
                };
                let (meta, name) = rest.split_once('\t').unwrap_or((rest, ""));
                match flag {
                    "H " => {}
                    "S " if sparse => skipped.push(name.to_owned()),
                    _ => return unknown("unsupported index flag: assume-unchanged/skip-worktree or unmerged entry"),
                }
                let fields: Vec<&str> = meta.split(' ').collect();
                if name.is_empty() || fields.len() != 3 || fields[2] != "0" {
                    return unknown("unsupported or unmerged index record");
                }
                if fields[0] == "160000" {
                    return nested("submodule/gitlink content is unsupported");
                }
                names.push(name.to_owned());
            }
            owned_fallback = (skipped, names);
            (&owned_fallback.0, &owned_fallback.1, true, None)
        }
    };
    if !skipped.is_empty() {
        sparse_paths(path, skipped, &read)?;
    }
    if names.len() as u64 > caps.index_entry_cap {
        return unknown("index inventory allowance exhausted (work.proposal_index_entry_cap)");
    }
    let mut blob_roots = BTreeSet::new();
    if need_reuc {
        blob_roots = undo_blobs(&text(&["ls-files", "--resolve-undo", "-z"])?, head.len(), caps.index_entry_cap)?;
    }
    if !blob_roots.is_empty() {
        root_types(&blob_roots, "blob", &read)?;
    }
    let exists = |p: PathBuf| std::fs::symlink_metadata(p).is_ok();
    if names.iter().any(|n| n == ".gitmodules") || exists(path.join(".gitmodules")) {
        return nested("submodule metadata is unsupported");
    }
    let cfg = read(
        &["config", "--name-only", "--get-regexp", r"^(filter\.(lfs\.|.*\.(clean|process|required)$)|core\.attributesfile$)"],
        None,
        true,
    )?;
    let (mut has_lfs_cfg, mut has_filter_cfg, mut has_core_attr) = (false, false, false);
    if let Some(raw) = cfg {
        for line in raw.lines().map(str::trim).filter(|l| !l.is_empty()) {
            if line.starts_with("filter.lfs.") {
                has_lfs_cfg = true;
            } else if line.starts_with("filter.") {
                has_filter_cfg = true;
            } else if line == "core.attributesfile" {
                has_core_attr = true;
            }
        }
    }
    if names.iter().any(|n| n == ".lfsconfig") || exists(path.join(".lfsconfig")) || exists(admin.join("lfs"))
        || exists(common.join("lfs")) || has_lfs_cfg
    {
        return nested("LFS material/configuration is unsupported");
    }
    if has_filter_cfg {
        return nested("configured content filters are unsupported for linked retirement");
    }
    let mut outputs = BTreeMap::new();
    if want.phantom {
        if !text(&["diff-index", "--cached", "--no-ext-diff", "--no-textconv", "--raw", "-z", &head, "--"])?.is_empty() {
            return unknown("phantom index differs from its preserved HEAD; staged roots retained");
        }
    } else {
        if !text(&["status", "--porcelain=v2", "-z", "--untracked-files=all", "--ignore-submodules=all"])?.is_empty() {
            return Err(Keep::Refused("dirty", "dirty index, worktree or untracked material; never rescue-committed".into()));
        }
        outputs = keepsakes(cx, path)?;
    }
    if !names.is_empty() && needs_filter_attr_check(path, &admin, &common, names, want.phantom, has_core_attr, caps.output_bytes) {
        let stdin: Vec<u8> = names.iter().flat_map(|n| n.bytes().chain([0])).collect();
        let passes: &[&[&str]] = if want.phantom {
            &[&["check-attr", "--cached", "--stdin", "-z", "filter"]]
        } else {
            &[&["check-attr", "--stdin", "-z", "filter"], &["check-attr", "--cached", "--stdin", "-z", "filter"]]
        };
        for args in passes {
            let attrs = read(args, Some(&stdin), false)?.unwrap_or_default();
            let fields: Vec<&str> = attrs.split('\0').collect();
            if !attrs.ends_with('\0') || fields.len() - 1 != 3 * names.len() {
                return unknown("attribute inventory is incomplete");
            }
            if (1..fields.len() - 1).step_by(3).any(|n| fields[n] != "filter") {
                return unknown("unexpected attribute inventory");
            }
            if (2..fields.len() - 1).step_by(3).any(|n| fields[n].eq_ignore_ascii_case("lfs")) {
                return nested("LFS attributes are unsupported");
            }
        }
    }
    let (roots, fetched, log, original) = roots_of(cx, &admin, &head)?;
    let (tree_roots, merged) = merge_tree(cx, &admin, head.len(), &read)?;
    if (roots.len() + blob_roots.len() + tree_roots.len()) as u64 > caps.record_cap {
        return unknown("worktree root inventory allowance exhausted");
    }
    root_types(&roots.union(&fetched).cloned().collect(), "commit", &read)?;
    let index_digest = match index_digest {
        Some(digest) => digest.to_owned(),
        None => {
            let bytes = read_small(&index_path, index_cap, false)
                .map_err(|e| Keep::Unknown(format!("index: {}", crate::text::strerror(&e))))?;
            sha256_hex(&bytes)
        }
    };
    let mut ids = Vec::new();
    for edge in [path.to_path_buf(), path.join(".git"), admin.clone(), common.clone()] {
        ids.push(if want.phantom && edge.starts_with(path) { None } else { identity(&edge)? });
    }
    let rules_digest = rules.map(|r| sha256_hex(&r)).unwrap_or_default();
    Ok(Snap {
        path: path.to_path_buf(),
        name: path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        admin,
        common,
        phantom: want.phantom,
        head,
        branch,
        roots: roots.into_iter().collect(),
        blob_roots: blob_roots.into_iter().collect(),
        tree_roots,
        fetched: fetched.into_iter().collect(),
        lease_lock: lock,
        superseded_by: None,
        outputs,
        identity: ids,
        digests: vec![sha256_hex(&config_bytes), rules_digest, index_digest, sha256_hex(&log), sha256_hex(&original), sha256_hex(&merged)],
        intent_dir: extents.last().cloned().unwrap_or_default(),
        extents,
        namespace: caps.rescue_namespace.clone(),
    })
}

/// The ignored files a removal would delete: only regenerable caches (`work.regenerable_ignored`,
/// `work.regenerable_suffixes`); anything else is a keepsake no branch holds. -> the job outputs among them, by
/// [`crate::trash_release::outputs_in`].
fn keepsakes(cx: &Cx, path: &Path) -> Result<BTreeMap<String, String>, Keep> {
    let ignored = ignored_caches(cx, path)?;
    // A fetched job output is ignored as a cache is, and this room's copy may be the only one.
    crate::trash_release::outputs_in(cx.st, cx.state, path, path, &ignored).map_err(|why| Keep::Refused("ignored-keepsake", why))
}

pub(crate) fn shelve_outputs(cx: &Cx, root: &Path, path: &Path, head: &str) -> Result<Option<String>, Keep> {
    let ignored = ignored_caches(cx, path)?;
    crate::trash_release::shelve_room(cx.st, cx.state, root, path, head, &ignored).map_err(|why| Keep::Refused("ignored-keepsake", why))
}

/// git's names of the room's ignored files, NUL by NUL; refused where one is no regenerable cache.
fn ignored_caches(cx: &Cx, path: &Path) -> Result<String, Keep> {
    let caps = &cx.st.retire;
    let ignored = cx.text(path, &["ls-files", "--others", "--ignored", "--exclude-standard", "--directory", "-z"])?;
    let rows = nul_records(&ignored, "ignored inventory")?;
    if rows.len() as u64 > caps.record_cap {
        return unknown("ignored inventory record allowance exhausted");
    }
    for name in rows {
        let parts: Vec<&str> = name.trim_end_matches('/').split('/').collect();
        if name.starts_with('/') || !clean_parts(name.trim_end_matches('/')) {
            return unknown("ignored inventory has an unsupported path");
        }
        let cache = parts.iter().any(|p| caps.regenerable.iter().any(|c| c == p));
        let suffix = !name.ends_with('/') && caps.regenerable_suffixes.iter().any(|s| !s.is_empty() && name.ends_with(s.as_str()));
        if !cache && !suffix {
            return Err(Keep::Refused("ignored-keepsake", format!("ignored files are not in git; keepsake retained: {name}")));
        }
    }
    Ok(ignored)
}

/// A room's private roots, the commits only its FETCH_HEAD names, and the raw HEAD reflog and ORIG_HEAD they were read from.
type Roots = (BTreeSet<String>, BTreeSet<String>, Vec<u8>, Vec<u8>);

/// Every commit the room may hold: HEAD, both sides of each private HEAD reflog line and ORIG_HEAD, and apart from them
/// what FETCH_HEAD alone names. Answers them with the reflog and ORIG_HEAD bytes the snapshot digests.
fn roots_of(cx: &Cx, admin: &Path, head: &str) -> Result<Roots, Keep> {
    let caps = &cx.st.retire;
    let mut roots = BTreeSet::from([head.to_owned()]);
    let log = small(&admin.join("logs/HEAD"), caps.output_bytes)?.unwrap_or_default();
    let text = String::from_utf8_lossy(&log);
    if !text.is_empty() && !text.ends_with('\n') {
        return unknown("HEAD reflog is truncated");
    }
    if text.lines().count() as u64 > caps.reflog_cap {
        return unknown("HEAD reflog inventory allowance exhausted");
    }
    let zero = "0".repeat(head.len());
    for line in text.lines() {
        let (_, old, new) = crate::gitread::reflog_header(line.split('\t').next().unwrap_or(line)).ok_or_else(|| Keep::Unknown("HEAD reflog has an unreadable record".into()))?;
        roots.extend([old.to_owned(), new.to_owned()].into_iter().filter(|o| *o != zero));
    }
    let original = small(&admin.join("ORIG_HEAD"), caps.output_bytes)?.unwrap_or_default();
    let named = String::from_utf8_lossy(&original).trim().to_owned();
    if !named.is_empty() {
        if !is_lower_hex(&named, head.len()) {
            return unknown("unsupported per-worktree ORIG_HEAD");
        }
        roots.insert(named);
    }
    let fetched = small(&admin.join("FETCH_HEAD"), caps.output_bytes)?.unwrap_or_default();
    let fetched = String::from_utf8_lossy(&fetched);
    if !fetched.is_empty() && !fetched.ends_with('\n') {
        return unknown("FETCH_HEAD is truncated");
    }
    for file in ADMIN_COMMITS {
        let raw = small(&admin.join(file), caps.output_bytes)?.unwrap_or_default();
        let named = String::from_utf8_lossy(&raw).trim().to_owned();
        if !named.is_empty() {
            if !is_lower_hex(&named, head.len()) {
                return unknown(format!("unsupported per-worktree {file}"));
            }
            roots.insert(named);
        }
    }
    let mut only_fetched = BTreeSet::new();
    for line in fetched.lines() {
        let mut fields = line.splitn(3, '\t');
        match (fields.next(), fields.next(), fields.next()) {
            (Some(o), Some("" | "not-for-merge"), Some(_)) if is_lower_hex(o, head.len()) => {
                only_fetched.insert(o.to_owned());
            }
            _ => return unknown("FETCH_HEAD has an unreadable record"),
        }
    }
    let only_fetched = only_fetched.difference(&roots).cloned().collect();
    Ok((roots, only_fetched, log, original))
}

/// The tree a room's leftover AUTO_MERGE names, and the file's bytes. A tree the store no longer holds (git prunes it like
/// any unreachable object) is nothing a removal can lose; an answer of any other shape keeps the room.
fn merge_tree(cx: &Cx, admin: &Path, len: usize, read: &Reader) -> Result<(Vec<String>, Vec<u8>), Keep> {
    let raw = small(&admin.join("AUTO_MERGE"), cx.st.retire.output_bytes)?.unwrap_or_default();
    let named = String::from_utf8_lossy(&raw).trim().to_owned();
    if named.is_empty() {
        return Ok((Vec::new(), raw));
    }
    if !is_lower_hex(&named, len) {
        return unknown("unsupported per-worktree AUTO_MERGE");
    }
    let got = read(&["cat-file", "--batch-check=%(objectname) %(objecttype)"], Some(format!("{named}\n").as_bytes()), false)?.unwrap_or_default();
    match got.trim_end() {
        said if said == format!("{named} tree") => Ok((vec![named], raw)),
        said if said == format!("{named} missing") => Ok((Vec::new(), raw)),
        _ => unknown("AUTO_MERGE names no readable tree"),
    }
}

/// Whether `/proc/locks` names `ino` (optionally skipping `FLOCK` rows after we already hold our own `FLOCK` guard).
/// An unreadable lock table answers true, which keeps the room.
fn proc_locks_has_inode(ino: u64, ignore_flock: bool) -> bool {
    // The device is left out: btrfs reports another one here than stat does, and a wrong match only keeps the room.
    let inode = format!(":{ino}");
    // fail-open-allow: an unreadable lock table answers held, which keeps the room
    fleetd_infra::fs::lock_table(Path::new(fleetd_infra::fs::LOCK_TABLE)).map_or(true, |t| {
        t.lines().any(|l| {
            let mut cols = l.split_whitespace();
            let _idx = cols.next();
            let kind = cols.next().unwrap_or("");
            !(ignore_flock && kind == "FLOCK") && cols.any(|w| w.ends_with(&inode))
        })
    })
}

/// Whether a program holds the lock file `path`: a flock(2) we cannot take, or any row of /proc/locks naming its inode (a
/// POSIX lock, which a flock never meets). A table that does not read, or a file that is no plain file, answers held.
fn lock_held(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else { return true };
    if !meta.is_file() || meta.nlink() != 1 || fleetd_infra::fs::LockGuard::try_existing(path).is_err() {
        return true;
    }
    proc_locks_has_inode(meta.ino(), false)
}

/// Acquire and hold every non-git `*.lock` file in `admin` across removal, closing the TOCTOU window between `observe` and
/// `git worktree remove`. Any Git dot-lock or held lock refuses before removal starts.
fn hold_admin_locks(admin: &Path) -> Result<Vec<fleetd_infra::fs::LockGuard>, Keep> {
    let mut held = Vec::new();
    for entry in std::fs::read_dir(admin).map_err(io)? {
        let entry = entry.map_err(io)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".lock") {
            continue;
        }
        if is_git_admin_lock(&name) {
            return Err(Keep::Refused("git-lock", format!("worktree admin has an active Git lock {name}")));
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            return Err(Keep::Refused("live-work", format!("a program holds its lock file {name}")));
        };
        if !meta.is_file() || meta.nlink() != 1 || proc_locks_has_inode(meta.ino(), false) {
            return Err(Keep::Refused("live-work", format!("a program holds its lock file {name}")));
        }
        let guard = fleetd_infra::fs::LockGuard::try_existing(&path)
            .map_err(|_| Keep::Refused("live-work", format!("a program holds its lock file {name}")))?;
        let Ok(locked_meta) = guard.metadata() else {
            return Err(Keep::Refused("live-work", format!("a program holds its lock file {name}")));
        };
        // Re-check /proc/locks for non-FLOCK (POSIX/OFD) locks after taking our own FLOCK guard.
        if locked_meta.ino() != meta.ino() || proc_locks_has_inode(locked_meta.ino(), true) {
            return Err(Keep::Refused("live-work", format!("a program holds its lock file {name}")));
        }
        held.push(guard);
    }
    Ok(held)
}

/// The fetched commits no branch and no remote's branch here points at now: those the room alone may hold.
fn unheld(cx: &Cx, root: &Path, snap: &Snap) -> Result<Vec<String>, Keep> {
    if snap.fetched.is_empty() {
        return Ok(Vec::new());
    }
    let mut args: Vec<&str> = Vec::with_capacity(4 + snap.fetched.len().min(64) * 2);
    args.extend(["for-each-ref", "--format=%(objectname)"]);
    if snap.fetched.len() <= 64 {
        for tip in &snap.fetched {
            args.push("--points-at");
            args.push(tip.as_str());
        }
    }
    args.extend(["refs/heads", "refs/remotes"]);
    let held = cx.text(root, &args)?;
    let held: BTreeSet<&str> = held.lines().collect();
    Ok(snap.fetched.iter().filter(|tip| !held.contains(tip.as_str())).cloned().collect())
}

/// The commits the removal must pin: the room's own roots and the fetched ones no branch holds, less every one the
/// trunk already holds. A trunk that does not read here, or an answer that does not, pins them all.
fn owed(cx: &Cx, root: &Path, snap: &Snap) -> Result<Vec<String>, Keep> {
    let tips = [snap.roots.clone(), unheld(cx, root, snap)?].concat();
    if tips.is_empty() {
        return Ok(tips);
    }
    let trunk = crate::commitproof::trunk_reference(root, &snap.common, &cx.git, cx.st.board.git_file_bytes).ok();
    let Some(trunk) = trunk.and_then(|short| crate::vcs::trunk_ref_full(&short)) else { return Ok(tips) };
    let asked = tips.join("\n") + "\n";
    let Ok(Some(off)) = cx.read(root, &["rev-list", "--stdin", "--not", &trunk], Some(asked.as_bytes()), false) else {
        return Ok(tips);
    };
    let off: BTreeSet<&str> = off.split_whitespace().collect();
    Ok(tips.into_iter().filter(|tip| off.contains(tip.as_str())).collect())
}

const PARSED_INDEX_CACHE_CAP: usize = 16;

struct CachedParsedIndex {
    parsed: ParsedIndex,
    digest: String,
}

/// The last field is when it was last asked for.
type ParsedIndexCacheEntry = (PathBuf, FileStamp, bool, u64, Arc<CachedParsedIndex>, std::time::Instant);

static PARSED_INDEX_CACHE: OnceLock<Mutex<Vec<ParsedIndexCacheEntry>>> = OnceLock::new();

fn parsed_index_cache() -> &'static Mutex<Vec<ParsedIndexCacheEntry>> {
    PARSED_INDEX_CACHE.get_or_init(|| {
        fleetd_infra::heap::sweep_static(parsed_index_cache, |held| held.retain(|e| e.5.elapsed() < fleetd_infra::filecache::IDLE));
        Mutex::new(Vec::new())
    })
}

fn load_parsed_index_cached(
    index_path: &Path,
    index_cap: u64,
    sparse: bool,
    entry_cap: u64,
) -> Result<Option<Arc<CachedParsedIndex>>, Keep> {
    let cache = parsed_index_cache();
    let pre = fleetd_infra::filecache::settled_file(index_path);
    if let Some((stamp, true)) = pre {
        let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held.iter().position(|(p, s, sp, cap, _, _)| {
            p == index_path && *s == stamp && *sp == sparse && *cap == entry_cap
        }) {
            held[pos].5 = std::time::Instant::now();
            let hit = Arc::clone(&held[pos].4);
            fleetd_infra::filecache::touch(&mut held, pos);
            return Ok(Some(hit));
        }
    }
    let Ok(raw) = read_small(index_path, index_cap, false) else {
        return Ok(None);
    };
    let Some(parsed) = parse_dirc_index(&raw, sparse, entry_cap)? else {
        return Ok(None);
    };
    let digest = sha256_hex(&raw);
    let built = Arc::new(CachedParsedIndex { parsed, digest });
    if let Some((stamp, true)) = pre {
        if fleetd_infra::filecache::settled_file(index_path) == Some((stamp, true)) {
            let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
            fleetd_infra::filecache::hold_newest(
                &mut held,
                PARSED_INDEX_CACHE_CAP,
                (index_path.to_path_buf(), stamp, sparse, entry_cap, Arc::clone(&built), std::time::Instant::now()),
                |a, b| a.0 == b.0 && a.2 == b.2 && a.3 == b.3,
            );
        }
    }
    Ok(Some(built))
}

struct ParsedIndex {
    names: Vec<String>,
    skipped: Vec<String>,
    has_reuc: bool,
}

/// Parse standard Git SHA-1 DIRC v2/v3 index bytes in-process so `snapshot` avoids spawning
/// `git ls-files -v --stage -z` (and `--resolve-undo -z` when no `REUC` extension is present).
/// Fails closed (`Ok(None)`) to `git ls-files` on v4, split-index/sparse-dir/unknown extensions,
/// assume-valid, stage != 0, intent-to-add, non-UTF-8 paths, or any malformed bytes.
fn parse_dirc_index(data: &[u8], sparse: bool, entry_cap: u64) -> Result<Option<ParsedIndex>, Keep> {
    const HEADER_LEN: usize = 12;
    const TRAILER_LEN: usize = 20;
    if data.len() < HEADER_LEN + TRAILER_LEN || &data[..4] != b"DIRC" {
        return Ok(None);
    }
    let version = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
    if !matches!(version, 2 | 3) {
        return Ok(None);
    }
    let count = u32::from_be_bytes([data[8], data[9], data[10], data[11]]) as usize;
    if count as u64 > entry_cap {
        return Ok(None);
    }
    let body_end = data.len() - TRAILER_LEN;
    let mut pos = HEADER_LEN;
    let mut names = Vec::with_capacity(count);
    let mut skipped = Vec::new();
    for _ in 0..count {
        if pos.saturating_add(62) > body_end {
            return Ok(None);
        }
        let mode = u32::from_be_bytes([data[pos + 24], data[pos + 25], data[pos + 26], data[pos + 27]]);
        let flags = u16::from_be_bytes([data[pos + 60], data[pos + 61]]);
        if (flags & 0xb000) != 0 {
            return Ok(None);
        }
        let extended = (flags & 0x4000) != 0;
        let mut is_skip = false;
        let hdr_len = if extended {
            if version < 3 || pos.saturating_add(64) > body_end {
                return Ok(None);
            }
            let ext_flags = u16::from_be_bytes([data[pos + 62], data[pos + 63]]);
            if ext_flags == 0x4000 {
                if !sparse {
                    return Ok(None);
                }
                is_skip = true;
            } else if ext_flags != 0 {
                return Ok(None);
            }
            64usize
        } else {
            62usize
        };
        let path_start = pos + hdr_len;
        let Some(rel_nul) = data[path_start..body_end].iter().position(|&b| b == 0) else {
            return Ok(None);
        };
        if rel_nul == 0 {
            return Ok(None);
        }
        let Ok(name) = std::str::from_utf8(&data[path_start..path_start + rel_nul]) else {
            return Ok(None);
        };
        let entry_len = (hdr_len + rel_nul + 8) & !7;
        if pos + entry_len > body_end || data[path_start + rel_nul..pos + entry_len].iter().any(|&b| b != 0) {
            return Ok(None);
        }
        match mode {
            0o100644 | 0o100755 | 0o120000 => {}
            0o160000 => return nested("submodule/gitlink content is unsupported"),
            _ => return Ok(None),
        }
        if is_skip {
            skipped.push(name.to_owned());
        }
        names.push(name.to_owned());
        pos += entry_len;
    }
    let mut has_reuc = false;
    while pos < body_end {
        if pos.saturating_add(8) > body_end {
            return Ok(None);
        }
        let sig = &data[pos..pos + 4];
        let ext_len = u32::from_be_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]]) as usize;
        let Some(next) = pos.checked_add(8).and_then(|p| p.checked_add(ext_len)) else {
            return Ok(None);
        };
        if next > body_end {
            return Ok(None);
        }
        match sig {
            b"REUC" => has_reuc = true,
            b"TREE" | b"EOIE" | b"IEOT" | b"UNTR" | b"FSMN" | b"SDAT" => {}
            _ => return Ok(None),
        }
        pos = next;
    }
    if pos != body_end {
        return Ok(None);
    }
    Ok(Some(ParsedIndex { names, skipped, has_reuc }))
}

/// Porcelain hides assume-unchanged entries. Require snapshot's native index proof;
/// a notice has no Git fallback. Rules permit skip bits here, not at retirement
/// without the full config and path checks. Bound cold reads on the width tick.
pub(crate) fn notice_index(admin: &Path, entry_cap: u64) -> bool {
    let sparse = admin.join("info/sparse-checkout").is_file();
    let limit = entry_cap.saturating_mul(8192).min(64 << 20);
    matches!(load_parsed_index_cached(&admin.join("index"), limit, sparse, entry_cap), Ok(Some(_)))
}

/// Notices never attempt to acquire locks. Leave even a possibly stale script lock for release to judge.
pub(crate) fn notice_admin(admin: &Path, limit: u64) -> Result<(), Keep> {
    admin_entries(admin, true, Some(limit), |_| true).map(|_| ())
}

fn admin_entries(admin: &Path, lease_locked: bool, sparse_limit: Option<u64>, held: impl Fn(&Path) -> bool) -> Result<Option<Vec<u8>>, Keep> {
    for (marker, _) in crate::board::OP_MARKERS {
        match std::fs::symlink_metadata(admin.join(marker)) {
            Ok(_) => return unknown("operation in progress; checkout state is not disposable"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io(e)),
        }
    }
    let mut rules = None;
    for entry in std::fs::read_dir(admin).map_err(io)? {
        let entry = entry.map_err(io)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if let (true, Some(limit)) = (name == "info", sparse_limit) {
            rules = Some(sparse_rules(&entry.path(), limit)?);
        } else if name.ends_with(".lock") && is_git_admin_lock(&name) {
            return Err(Keep::Refused("git-lock", format!("worktree admin has an active Git lock {name}")));
        } else if name.ends_with(".lock") {
            // A script's own lock file in the admin outlives its script. One nobody holds is left over; one somebody holds is
            // work under way in this room.
            if held(&entry.path()) {
                return Err(Keep::Refused("live-work", format!("a program holds its lock file {name}")));
            }
        } else if !(ADMIN_FIXED.contains(&name.as_str()) || ADMIN_PLAIN.contains(&name.as_str()) || ADMIN_PINNED.contains(&name.as_str())
            || is_admin_cache(&name)
            || (lease_locked && name == "locked")) {
            // A plain file there is most often a mark some project's script left: say where it is and what frees the room.
            let marks = name != "locked" && entry.file_type().is_ok_and(|t| t.is_file());
            let way = if marks { ": none of git's own files. If a script of yours wrote it, delete that one file and release again" } else { "" };
            return Err(Keep::Refused("admin-material", format!("unsupported per-worktree root/state or lock: {}{way}", entry.path().display())));
        } else if ADMIN_PLAIN.contains(&name.as_str()) || ADMIN_PINNED.contains(&name.as_str()) || is_admin_cache(&name) {
            let meta = std::fs::symlink_metadata(entry.path()).map_err(io)?;
            if !meta.is_file() || meta.nlink() != 1 {
                return unknown(format!("unsupported per-worktree {name} alias/type"));
            }
        }
    }
    Ok(rules)
}

/// The bytes of a room's sparse-checkout rules: `info`, its admin's folder of that name, holds them and nothing else.
pub(crate) fn sparse_rules(info: &Path, limit: u64) -> Result<Vec<u8>, Keep> {
    for child in std::fs::read_dir(info).map_err(io)? {
        let child = child.map_err(io)?;
        if child.file_name() != "sparse-checkout" {
            return unknown(format!("unsupported per-worktree info child: {}", child.file_name().to_string_lossy()));
        }
    }
    read_small(&info.join("sparse-checkout"), limit, true).map_err(io)
}

pub(crate) type Reader<'r> = dyn Fn(&[&str], Option<&[u8]>, bool) -> Result<Option<String>, Keep> + 'r;

pub(crate) fn private_config(limit: u64, admin: &Path, has_rules: bool, read: &Reader) -> Result<(Vec<u8>, bool), Keep> {
    let file = admin.join("config.worktree");
    let raw = match read_small(&file, limit, true) {
        Ok(raw) => Some(raw),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(io(e)),
    };
    let entries = match raw {
        None => String::new(),
        Some(_) => read(&["config", "--file", &file.to_string_lossy(), "--no-includes", "--null", "--list"], None, false)?.unwrap_or_default(),
    };
    let mut sparse: BTreeMap<String, String> = BTreeMap::new();
    for item in nul_records(&entries, "per-worktree configuration")? {
        let (key, value) = item.split_once('\n').map_or((item, None), |(k, v)| (k, Some(v)));
        if key == "core.hookspath" {
            continue;
        }
        // Without rules only a turned-off sparse checkout is fine: `git sparse-checkout disable` in a full room writes the
        // three keys false and no rules file, and such a room checks out every path, so nothing is hidden from the read.
        let fine = SPARSE_KEYS.contains(&key) && !sparse.contains_key(key) && match value {
            Some("false") => true,
            Some("true") => has_rules && key != "index.sparse",
            _ => false,
        };
        if !fine {
            return unknown("unsupported per-worktree configuration beyond the managed hooks pin and sparse checkout");
        }
        sparse.insert(key.to_owned(), value.unwrap_or_default().to_owned());
    }
    if has_rules {
        let applies = read(&["config", "--local", "--type=bool", "--get", "extensions.worktreeConfig"], None, true)?;
        if !sparse.contains_key("core.sparsecheckout") || applies.as_deref() != Some("true\n") {
            // The second is one key of the whole repository: while it is off, git reads no room's own config.
            let own = sparse.get("core.sparsecheckout").map_or("no value", String::as_str);
            let repo = applies.as_deref().map_or("no value", str::trim);
            return unknown(format!(
                "sparse-checkout rules lack applicable per-worktree configuration: read core.sparseCheckout = {own} in {}, \
                 extensions.worktreeConfig = {repo} in the repository's config; git applies the rules only where both are true",
                file.display()
            ));
        }
    }
    let active = sparse.get("core.sparsecheckout").is_some_and(|v| v == "true");
    Ok((raw.unwrap_or_default(), active))
}

pub(crate) fn sparse_paths(path: &Path, skipped: &[String], read: &Reader) -> Result<(), Keep> {
    let (mut gone, mut dirs) = (BTreeSet::new(), BTreeSet::from([path.to_path_buf()]));
    for name in skipped {
        if !clean_parts(name) {
            return unknown("unsupported skip-worktree path");
        }
        let parts: Vec<&str> = name.split('/').collect();
        let mut at = path.to_path_buf();
        for (i, part) in parts.iter().enumerate() {
            at.push(part);
            if gone.contains(&at) {
                break;
            }
            if dirs.contains(&at) && i < parts.len() - 1 {
                continue;
            }
            match std::fs::symlink_metadata(&at) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    gone.insert(at.clone());
                    break;
                }
                Ok(m) if i < parts.len() - 1 && m.is_dir() => {
                    dirs.insert(at.clone());
                }
                _ => return unknown("skip-worktree path or aliased ancestor is present"),
            }
        }
    }
    let stdin: Vec<u8> = skipped.iter().flat_map(|n| n.bytes().chain([0])).collect();
    if read(&["sparse-checkout", "check-rules", "-z"], Some(&stdin), false)?.is_some_and(|o| !o.is_empty()) {
        return unknown("skip-worktree path is included by the sparse-checkout rules");
    }
    Ok(())
}

/// The blobs `git ls-files --resolve-undo -z` names: the sides of the conflicts a room settled, which only its index may name.
pub(crate) fn undo_blobs(undo: &str, len: usize, cap: u64) -> Result<BTreeSet<String>, Keep> {
    let (mut blobs, mut seen) = (BTreeSet::new(), BTreeSet::new());
    for (n, entry) in nul_records(undo, "resolve-undo inventory")?.into_iter().enumerate() {
        if n as u64 >= cap {
            return unknown("resolve-undo inventory allowance exhausted (work.proposal_index_entry_cap)");
        }
        let (meta, name) = entry.split_once('\t').unwrap_or((entry, ""));
        let f: Vec<&str> = meta.split(' ').collect();
        let fine = f.len() == 3 && ["100644", "100755", "120000"].contains(&f[0]) && is_lower_hex(f[1], len)
            && ["1", "2", "3"].contains(&f[2]) && !name.is_empty() && !name.starts_with('/') && clean_parts(name);
        if !fine {
            return unknown("unsupported resolve-undo mode, stage, oid or path");
        }
        if !seen.insert((name.to_owned(), f[2].to_owned())) {
            return unknown("duplicate resolve-undo path/stage");
        }
        blobs.insert(f[1].to_owned());
    }
    Ok(blobs)
}

/// Asks one `git cat-file --batch` for the trunk's own `.gitignore`: the remote's head first, a local trunk where there is none.
pub(crate) const TRUNK_IGNORES_ASK: &str = "refs/remotes/origin/HEAD:.gitignore\nrefs/remotes/origin/main:.gitignore\nrefs/remotes/origin/master:.gitignore\nrefs/heads/main:.gitignore\nrefs/heads/master:.gitignore\n";

/// The answer to [`TRUNK_IGNORES_ASK`]: the file's id and its patterns as options of `git ls-files`. A folder keeps
/// the ignore file of its own day, so a file the trunk ignores since then reads there as somebody's work. None when
/// no trunk has the file or the answer does not read.
pub(crate) fn trunk_ignores(answer: &str) -> Option<(String, Vec<String>)> {
    let mut rest = answer;
    loop {
        let (header, after) = rest.split_once('\n')?;
        let words: Vec<&str> = header.split(' ').collect();
        let [id, "blob", size] = words[..] else {
            rest = header.ends_with(" missing").then_some(after)?;
            continue;
        };
        let rules = after.get(..size.parse().ok()?)?.lines().map(|l| if l.ends_with("\\ ") { l } else { l.trim_end_matches(' ') })
            .filter(|l| !l.is_empty() && !l.starts_with('#')).map(|l| format!("--exclude={l}")).collect();
        return Some((id.to_owned(), rules));
    }
}

fn root_types(roots: &BTreeSet<String>, kind: &str, read: &Reader) -> Result<(), Keep> {
    let stdin: String = roots.iter().map(|r| format!("{r}\n")).collect();
    let got = read(&["cat-file", "--batch-check=%(objectname) %(objecttype)"], Some(stdin.as_bytes()), false)?.unwrap_or_default();
    let want: String = roots.iter().map(|r| format!("{r} {kind}\n")).collect();
    if got != want {
        return unknown(format!("worktree root batch is incomplete, reordered or not readable {kind}s"));
    }
    Ok(())
}

fn record(snap: &Snap, phase: &str, refs: &[String]) -> Result<PathBuf, Keep> {
    let mut head = None;
    let mut doc = json!({"schema": SCHEMA, "phase": phase, "ts": crate::clock::iso(crate::clock::now()), "snapshot": snap.json(), "refs": refs});
    // Index just these completions by full HEAD. Keep each receipt immutable without making a
    // prompt enumerate every retirement the store has ever seen.
    if let ("completed", Some(seat)) = (phase, &snap.superseded_by) {
        doc["disposition"] = json!("superseded");
        doc["seat"] = json!(seat);
        head = Some(snap.head.as_str());
    }
    write_record(&snap.intent_dir, head, phase, &doc)
}

// writes: fleet's own
fn write_record(journal: &Path, head: Option<&str>, phase: &str, doc: &Value) -> Result<PathBuf, Keep> {
    let dir = head.map_or_else(|| journal.to_path_buf(), |head| journal.join(head));
    std::fs::create_dir_all(&dir).map_err(|e| Keep::Unknown(format!("intent journal: {}", crate::text::strerror(&e))))?;
    if real(&dir)? != dir {
        return unknown("intent journal changed after observation");
    }
    let name = format!("{phase}-{}.json", hex_encode(&random_bytes::<16>().map_err(io)?));
    let mut bytes = fleetd_infra::json::encode(doc).map_err(|e| Keep::Unknown(e.to_string()))?;
    bytes.push(b'\n');
    fleetd_infra::fs::replace_atomic(&dir.join(&name), &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|e| Keep::Unknown(format!("intent journal: {e}")))?;
    Ok(dir.join(name))
}

/// The completed supersession of a tip that has no room to retire: the same receipt, naming its successor. Nothing is
/// removed, so nothing is pinned. `proven`: the trunk held the successor, or its row had ended, when this was filed.
#[allow(clippy::too_many_arguments)] // the store, and the six words of the receipt
pub(crate) fn file_superseded(st: &Settings, state: &Path, root: &Path, seat: &str, branch: &str, tip: &str, by: &str, reason: &str, proven: bool) -> Result<PathBuf, Keep> {
    let (_, common) = crate::vcs::common_of(root).ok_or_else(|| Keep::Unknown("the repository's git directory does not read".into()))?;
    let journal = intent_dir(&Cx::new(st, state), &common);
    std::fs::create_dir_all(&journal).map_err(io)?;
    let journal = real(&journal)?;
    let doc = json!({"schema": SCHEMA, "phase": "completed", "ts": crate::clock::iso(crate::clock::now()), "disposition": "superseded",
        "seat": seat, "successor": by, "reason": reason, "refs": [], "proven": proven,
        "snapshot": {"head": tip, "branch": format!("refs/heads/{branch}"), "phantom": false, "common": common, "intent_directory": journal}});
    write_record(&journal, Some(tip), "completed", &doc)
}

/// Positive evidence only: a release, not an intent, by the seat that owes this exact row, or by any agent where the
/// receipt is proven (a lane of no known seat, `""`, is settled by such a one alone), as (lane, head, the successor
/// the receipt names). A receipt that names none speaks for a conflict alone; a named one is the caller's to prove.
/// Read only the candidate heads within the existing retirement bounds.
/// Unread, legacy, oversized or ambiguous evidence leaves the duty outstanding.
pub fn superseded_tips(
    state: &Path,
    common: &Path,
    seat: &str,
    rows: &BTreeMap<(&str, &str), i64>,
    now: f64,
) -> BTreeSet<(String, String, Option<String>)> {
    let mut settled = BTreeSet::new();
    if rows.is_empty() {
        return settled;
    }
    let Ok(st) = Settings::load(state) else { return settled };
    let Ok(dir) = real(&intent_dir(&Cx::new(&st, state), common)) else { return settled };
    let heads: BTreeSet<_> = rows.keys().map(|(_, head)| *head).collect();
    let cap = st.retire.record_cap as usize;
    let entries = heads.into_iter().take(cap).filter_map(|head| {
        if !oid(head) {
            return None;
        }
        let bucket = dir.join(head);
        if !bucket.symlink_metadata().ok()?.is_dir() {
            return None;
        }
        Some(std::fs::read_dir(bucket).ok()?.map(move |entry| (head, entry)))
    });
    let mut remaining = st.retire.output_bytes;
    for (head, entry) in entries.flatten().take(cap) {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let Some(nonce) = name.to_str().and_then(|s| s.strip_prefix("completed-")).and_then(|s| s.strip_suffix(".json")) else { continue };
        if !is_lower_hex(nonce, 32) {
            continue;
        }
        let Ok(bytes) = read_small(&entry.path(), remaining, true) else { continue };
        remaining -= bytes.len() as u64;
        let Ok(doc) = fleetd_infra::json::decode_strict(&bytes) else { continue };
        let snap = &doc["snapshot"];
        if doc["schema"] != SCHEMA || doc["phase"] != "completed" || doc["disposition"] != "superseded"
            || (doc["proven"] != true && (seat.is_empty() || doc["seat"] != seat))
            || snap["head"] != head || snap["phantom"] != false || snap["common"].as_str().map(Path::new) != Some(common)
            || snap["intent_directory"].as_str().map(Path::new) != Some(dir.as_path()) {
            continue;
        }
        let Some(lane) = snap["branch"].as_str().and_then(|s| s.strip_prefix("refs/heads/")) else { continue };
        let Some(&ended) = rows.get(&(lane, head)) else { continue };
        let successor = match &doc["successor"] {
            Value::Null => None,
            Value::String(by) if oid(by) => Some(by.clone()),
            Value::String(by) if by.starts_with("task/") => Some(by.clone()),
            _ => continue,
        };
        let Some(stamp) = doc["ts"].as_str() else { continue };
        let Some(at) = crate::clock::parse_stamp(stamp) else { continue };
        if at > ended as f64 && at <= now && crate::clock::iso(at) == stamp {
            settled.insert((lane.to_owned(), head.to_owned(), successor));
        }
    }
    settled
}

/// One look at a rescue namespace: where the store sits, the directory git is invoked from, and the bytes it points at.
/// A room being retired looks from its own checkout at the allowance its settings name; a room in the trash looks from its
/// own common store, where no setting is at hand, and so reads without one.
pub struct Look<'a> {
    /// The git every read of this look runs under, with its own timeout.
    pub git: &'a Git,
    /// The repository's common store, whose `refs/` a loose ref file sits in.
    pub common: &'a Path,
    /// The directory git runs from.
    pub dir: &'a Path,
    /// The store-posing variables the call carries (`GIT_DIR` and friends); a live room needs none, since git finds the
    /// store through the checkout it was invoked in.
    pub env: &'a [(&'a str, &'a str)],
    /// The most bytes one answer may hold, or `None` to read without one.
    pub bound: Option<usize>,
}

pub(crate) fn inventory(look: &Look, prefix: &str) -> Result<BTreeMap<String, (String, String)>, Keep> {
    let bound = look.bound.unwrap_or(usize::MAX);
    let how = How { read: true, raw: true, unset: &crate::vcs::SELECTION_ENV, env: look.env, ..How::default() };
    let ran = look.git.call(look.dir, &["for-each-ref", "--format=%(refname)%00%(objectname)%00%(symref)", prefix], how);
    if !ran.ok() || !ran.err.is_empty() || ran.out.len() > bound {
        let why = if ran.err.is_empty() {
            if ran.out.len() > bound { "local rescue ref inventory is truncated (work.proposal_output_bytes)".to_owned() } else { "local Git read failed: for-each-ref".to_owned() }
        } else {
            ran.err
        };
        return unknown(why);
    }
    if !ran.out.is_empty() && !ran.out.ends_with('\n') {
        return unknown("local rescue ref inventory is truncated");
    }
    let mut out = BTreeMap::new();
    for line in ran.out.lines() {
        let f: Vec<&str> = line.split('\0').collect();
        if f.len() != 3 || !f[0].starts_with(prefix) || out.contains_key(f[0]) {
            return unknown("local rescue ref inventory is not bound to its namespace");
        }
        out.insert(f[0].to_owned(), (f[1].to_owned(), f[2].to_owned()));
    }
    Ok(out)
}

pub fn rescue_pin(look: &Look, prefix: &str, pins: &[(String, String)]) -> Result<Vec<String>, Keep> {
    if !prefix.starts_with("refs/rescue/") {
        return unknown("work.gc_rescue_namespace must remain below refs/rescue/");
    }
    let Some((first, _)) = pins.first() else {
        return Ok(Vec::new()); // the caller read every root as held elsewhere
    };
    let format = look.git.call(look.dir, &["check-ref-format", first], How::default());
    if !format.ok() {
        return unknown("invalid local preservation ref prefix");
    }
    let existing = inventory(look, prefix)?;
    let mut lines = vec!["start".to_owned()];
    for (name, tip) in pins {
        let verb = match existing.get(name.as_str()) {
            Some((at, sym)) if at != tip || !sym.is_empty() => {
                return unknown(format!("symbolic or wrong-target local rescue ref collision: {name}"))
            }
            Some(_) => "verify",
            None if std::fs::symlink_metadata(look.common.join(name)).is_ok() => {
                return unknown(format!("unreadable or symbolic local rescue ref collision: {name}"))
            }
            None => "create",
        };
        lines.extend(["option no-deref".to_owned(), format!("{verb} {name} {tip}")]);
    }
    lines.extend(["prepare".to_owned(), "commit".to_owned()]);
    let payload = lines.join("\n") + "\n";
    if let Some(bound) = look.bound.filter(|bound| payload.len() > *bound) {
        return unknown(format!("local rescue transaction input allowance exhausted ({bound} bytes)"));
    }
    let how = How { stdin: Some(payload.as_bytes()), unset: &crate::vcs::SELECTION_ENV, env: look.env, ..How::default() };
    let ran = look.git.call(look.dir, &["update-ref", "--stdin"], how);
    if !ran.ok() {
        let why = if ran.err.is_empty() { "local rescue transaction outcome UNKNOWN".to_owned() } else { ran.err };
        return Err(Keep::Refused("preservation-unknown", why));
    }
    Ok(pins.iter().map(|(name, _)| name.clone()).collect())
}

fn verify(cx: &Cx, root: &Path, snap: &Snap) -> Result<(), Keep> {
    // The room's own look at its rescue namespace: git and the allowance run from the checkout, and git finds the store
    // through it, so no store-posing variable is needed.
    let look = Look { git: &cx.git, common: &snap.common, dir: root, env: &[], bound: Some(cx.st.retire.output_bytes as usize) };
    let now = inventory(&look, &snap.prefix())?;
    for (name, tip) in snap.pins() {
        if now.get(name.as_str()) != Some(&(tip, String::new())) {
            return unknown(format!("local rescue ref changed before removal: {name}"));
        }
    }
    Ok(())
}

/// The last look, with nothing slow after it. The caller's custody check and the ignored-file walk take seconds between
/// them, and what comes meanwhile is work all the same: a program in the room, which git's removal never asks about, or a
/// commit on its detached HEAD, which only the room's own reflog names and no pin holds.
fn still(cx: &Cx, snap: &Snap) -> Result<(), Keep> {
    if snap.phantom {
        return Ok(());
    }
    if let Some(why) = occupants(&snap.path)? {
        return Err(Keep::Refused("live-work", why));
    }
    let head = small(&snap.admin.join("HEAD"), cx.st.retire.output_bytes)?.unwrap_or_default();
    let head = String::from_utf8_lossy(&head);
    let (_, _, log, original) = roots_of(cx, &snap.admin, &snap.head)?;
    if head.trim().trim_start_matches("ref: ") != snap.branch.as_deref().unwrap_or(&snap.head)
        || snap.digests.get(3..5) != Some(&[sha256_hex(&log), sha256_hex(&original)])
    {
        return unknown("its HEAD moved after the last custody check");
    }
    Ok(())
}

/// What one retirement did: the lines a reader gets, whether the room went, whether its completion receipt was
/// written, and the keep that stopped it.
pub struct Retired {
    pub lines: Vec<String>,
    pub retired: bool,
    pub receipt_ok: bool,
    pub kept: Option<Keep>,
}

impl Retired {
    /// Why the room stayed: its own lines, and whether it stayed because a process is still working there.
    pub fn kept(&self) -> Option<Kept> {
        (!self.retired).then(|| Kept { lines: self.lines.join("; "), live_work: self.kept.as_ref().is_some_and(|k| k.is_live_work()) })
    }
}

/// A room that stayed: what its own inspection says, and whether it stayed because a live process is in it.
pub struct Kept {
    pub lines: String,
    pub live_work: bool,
}

pub fn retire(
    cx: &Cx,
    root: &Path,
    path: &Path,
    observe: &mut dyn FnMut() -> Result<Snap, Keep>,
    last: &mut dyn FnMut(&Snap) -> Result<(), Keep>,
    remove: &mut dyn FnMut(&Snap) -> Result<(), String>,
) -> Retired {
    let mut before: Option<Snap> = None;
    let mut attempted = false;
    let mut run = || -> Result<Vec<String>, Keep> {
        not_a_home(cx.state, path)?;
        let seen = before.insert(observe()?).clone();
        let snap = before.insert(Snap { roots: owed(cx, root, &seen)?, ..seen.clone() }).clone();
        if (snap.roots.len() + snap.blob_roots.len() + snap.tree_roots.len()) as u64 > cx.st.retire.record_cap {
            return unknown("worktree root inventory allowance exhausted (work.proposal_record_cap)");
        }
        record(&snap, "intent", &[])?;
        let look = Look { git: &cx.git, common: &snap.common, dir: root, env: &[], bound: Some(cx.st.retire.output_bytes as usize) };
        let refs = rescue_pin(&look, &snap.prefix(), &snap.pins())?;
        if observe()? != seen {
            return unknown("checkout identity, state or roots changed after local pins");
        }
        if owed(cx, root, &seen)?.iter().any(|tip| !snap.roots.contains(tip)) {
            return unknown("the trunk or a branch that held one of its commits moved after local pins; release it again");
        }
        verify(cx, root, &snap)?;
        if extents(cx, &snap.path, &snap.admin, &snap.common, snap.phantom)? != snap.extents {
            return unknown("retained storage placement changed after observation");
        }
        last(&snap)?;
        not_a_home(cx.state, path)?;
        // The last custody check can outlive the second snapshot. Git's unforced
        // worktree removal protects ordinary edits, but not ignored files.
        if !snap.phantom {
            keepsakes(cx, &snap.path)?;
        }
        let _admin_locks = hold_admin_locks(&snap.admin)?;
        still(cx, &snap)?;
        attempted = true;
        remove(&snap).map_err(Keep::Unknown)?;
        Ok(refs)
    };
    match run() {
        Ok(refs) => {
            let snap = before.expect("observed before removal");
            let mut lines = vec![format!(
                "parked {} — linked checkout retired; all branches/common objects kept; local roots: {}",
                path.display(),
                if refs.is_empty() { "none, the trunk holds every commit it named".to_owned() } else { refs.join(", ") }
            )];
            let receipt = record(&snap, "completed", &refs);
            if let Err(e) = &receipt {
                lines.push(format!("removal completed; completion receipt failed ({}); intent and pins remain; next: {}", e.why(), inspect(root, &snap)));
            }
            Retired { lines, retired: true, receipt_ok: receipt.is_ok(), kept: None }
        }
        Err(keep) if attempted => {
            let rescue = before.as_ref().map(|s| inspect(root, s)).unwrap_or_default();
            let line = format!("FAILED {} ({}) — native removal attempted; inspect potentially partial checkout state; rescue refs were verified before removal; next: {}; inspect current rescue refs: {rescue}",
                path.display(), keep.why(), next_command(root, path, "removal-attempted", before.as_ref()));
            Retired { lines: vec![line], retired: false, receipt_ok: true, kept: Some(keep) }
        }
        Err(keep) => {
            let line = format!("SKIPPED {} ({}); any local rescue refs retained", path.display(), kept_line(root, path, &keep, before.as_ref()));
            Retired { lines: vec![line], retired: false, receipt_ok: true, kept: Some(keep) }
        }
    }
}

/// The processes in `path`: those whose cwd sits in it, and those holding a file in it open (one /proc pass, the board's census).
pub fn occupants(path: &Path) -> Result<Option<String>, Keep> {
    occupants_by(None, path)
}

pub fn occupants_by(caller: Option<u32>, path: &Path) -> Result<Option<String>, Keep> {
    Ok(occupants_claim(caller, path)?.0)
}

pub fn occupants_claim(caller: Option<u32>, path: &Path) -> Result<(Option<String>, bool), Keep> {
    let key = path.to_string_lossy().into_owned();
    let census = crate::board::occupants_by(caller, &[key.as_str()]);
    if !census.read {
        return unknown("occupancy UNKNOWN (process census unreadable)");
    }
    Ok((census.held(path, Path::new(crate::board::PROC)), census.own_only))
}

/// Every folder a seat record names as its own (`worktree`, `cwd`), with that seat: a seat at rest, asleep or
/// waiting for its restart has no process to hold its folder, only its record. Err: a record that did not read, so
/// no folder is proven to be nobody's.
pub(crate) fn recorded_homes(global: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    let unread = |path: &Path, why: String| format!("the seat record {} did not read ({why}), so whose folder this is stays UNKNOWN", path.display());
    let mut out = Vec::new();
    for dir in [global.join("fleetd-front").join("seats"), global.join("seats")] {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(unread(&dir, e.to_string())),
        };
        for entry in entries {
            let path = entry.map_err(|e| unread(&dir, e.to_string()))?.path();
            let Some(seat) = path.file_name().and_then(|n| n.to_str()).and_then(fleetd_infra::seat_name::record_of) else { continue };
            // fail-open-allow: only a record gone since the listing is passed over; every other failed read keeps every room.
            let bytes = match fleetd_infra::filecache::read_bounded(&path, 1 << 20) {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(unread(&path, e.to_string())),
            };
            let record: serde_json::Map<String, Value> = serde_json::from_slice(&bytes).map_err(|e| unread(&path, e.to_string()))?;
            if record.get("retired") == Some(&Value::Bool(true)) {
                continue;
            }
            match fleetd_seats::record::archive_live(global, seat) {
                Ok((Some(_), None)) => continue,
                Ok((None, None)) => {}
                Ok((_, Some(err))) | Err(err) => {
                    return Err(unread(&fleetd_seats::record::archive_path(global, seat), err.to_string()));
                }
            }
            for home in ["worktree", "cwd"].iter().filter_map(|k| record.get(*k).and_then(Value::as_str)) {
                if Path::new(home).is_absolute() {
                    out.push((seat.to_owned(), std::fs::canonicalize(home).unwrap_or_else(|_| PathBuf::from(home))));
                }
            }
        }
    }
    Ok(out)
}

/// Why `room` stays for a seat record: one names it, or a folder inside it. None: no record does.
pub(crate) fn home_of_a_seat(homes: &[(String, PathBuf)], room: &Path) -> Option<String> {
    let real = std::fs::canonicalize(room).unwrap_or_else(|_| room.to_path_buf());
    homes.iter().find(|(_, home)| home.starts_with(&real)).map(|(seat, _)| format!("a seat's home (the record of seat {seat} names it)"))
}

pub(crate) fn not_a_home(state: &Path, path: &Path) -> Result<(), Keep> {
    let homes = recorded_homes(state).map_err(Keep::Unknown)?;
    home_of_a_seat(&homes, path).map_or(Ok(()), |why| Err(Keep::Refused("seat-home", why)))
}

/// Whether this resident runs from inside `path`: removing it would pull the binary out from under the front. A path
/// that does not resolve answers yes, which keeps the room.
pub fn runs_from(path: &Path) -> bool {
    match (fleetd_infra::proc::own_exe().and_then(std::fs::canonicalize), std::fs::canonicalize(path)) {
        (Ok(exe), Ok(room)) => exe.starts_with(room),
        _ => true,
    }
}

pub fn remove_room(cx: &Cx, root: &Path, snap: &Snap, reason: Option<&str>, landed: bool) -> Result<(), String> {
    let (r, p) = (root, snap.path.to_string_lossy());
    let mut unlocked = false;
    if snap.lease_lock.is_some() {
        let ran = cx.git.run(r, &["worktree", "unlock", &p]);
        if !ran.ok() {
            return Err(format!("the lease unlock failed ({})", ran.err));
        }
        unlocked = true;
    }
    let how = How { unset: &crate::vcs::SELECTION_ENV, ..How::default() };
    let aside = if landed && kind(root, &snap.path) == Some("lane") { crate::spare::aside(cx, snap)? } else { None };
    let ran = cx.git.call(r, &["-c", "status.showUntrackedFiles=all", "worktree", "remove", &p], how);
    if ran.ok() {
        if let Some(aside) = aside {
            aside.keep();
        }
        crate::gone::leave(root, &snap.path, cx.st.retire.gone_room_h);
        return Ok(());
    }
    let mut why = if ran.err.is_empty() { "native removal refused".to_owned() } else { ran.err };
    if let Some(Err(lost)) = aside.map(|a| a.back(snap)) {
        why = format!("{why}; {lost}");
    }
    if let (true, Some(reason)) = (unlocked && snap.path.is_dir(), reason) {
        let back = cx.git.run(r, &["worktree", "lock", "--reason", reason, &p]);
        why = format!("{why}; its lock ({reason}) {}", if back.ok() { "is back".to_owned() } else { format!("could NOT be put back: {}", back.err) });
    }
    Err(why)
}

/// Fail-closed pre-check for `git check-attr --stdin -z filter`: under OBSERVATION_ENV
/// (`GIT_ATTR_NOSYSTEM=1`, `GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL=/dev/null`) and after `status`+`keepsakes`
/// verified zero untracked/ignored files, `filter` attributes can come only from tracked `.gitattributes`,
/// `$COMMON/info/attributes`, `$ADMIN/info/attributes`, `core.attributesfile`, or the user's XDG/HOME git attributes.
/// Returns `false` only when every existing source is readable and mentions neither `filter` nor `[attr]`.
fn needs_filter_attr_check(path: &Path, admin: &Path, common: &Path, names: &[String], phantom: bool, has_core_attr: bool, limit: u64) -> bool {
    if has_core_attr {
        return true;
    }
    if attr_file_may_define_filter(&common.join("info/attributes"), limit)
        || attr_file_may_define_filter(&admin.join("info/attributes"), limit)
    {
        return true;
    }
    if let Some(user_attr) = user_git_attributes_path() {
        if attr_file_may_define_filter(&user_attr, limit) {
            return true;
        }
    }
    for name in names {
        if name == ".gitattributes" || name.ends_with("/.gitattributes") {
            if phantom {
                return true;
            }
            match read_small(&path.join(name), limit, false) {
                Ok(bytes) if !bytes_may_define_filter(&bytes) => {}
                _ => return true,
            }
        }
    }
    false
}

fn user_git_attributes_path() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("git/attributes"));
    }
    std::env::var_os("HOME").filter(|v| !v.is_empty()).map(|h| PathBuf::from(h).join(".config/git/attributes"))
}

fn attr_file_may_define_filter(path: &Path, limit: u64) -> bool {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => true,
        Ok(_) => match read_small(path, limit, false) {
            Ok(bytes) => bytes_may_define_filter(&bytes),
            Err(_) => true,
        },
    }
}

fn bytes_may_define_filter(bytes: &[u8]) -> bool {
    bytes.windows(6).any(|w| w.eq_ignore_ascii_case(b"filter") || w.eq_ignore_ascii_case(b"[attr]"))
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    #[test]
    fn rescue_inventory_requires_a_complete_symref_field() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("rescue-frame-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let bin = dir.join("git");
        std::fs::write(&bin, "#!/bin/sh\nprintf '%b' \"$INVENTORY\"\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        let git = Git { timeout: std::time::Duration::from_secs(10) };
        let prefix = "refs/rescue/trash/toy/";
        let oid = "a".repeat(40);
        let name = format!("{prefix}{oid}");
        let row = format!(r"{name}\000{oid}\000");
        let read = |raw: &str| crate::git::with_bin(Some(&bin), || {
            inventory(&Look { git: &git, common: &dir, dir: &dir, env: &[("INVENTORY", raw)], bound: None }, prefix)
        });
        assert!(read("").unwrap().is_empty());
        assert_eq!(read(&format!("{row}\n")).unwrap()[&name], (oid, String::new()));
        // A successful read cut just before a symbolic target looks exactly like a direct pin without its LF.
        let short = read(&row);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(short.unwrap_err().why(), "local rescue ref inventory is truncated");
    }

    fn git_fixture(cwd: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .current_dir(cwd)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    fn make_linked_room(tag: &str, gitattributes: Option<&str>) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        let pid = std::process::id();
        let base = std::env::temp_dir().join(format!("g5-retire-p13m-{tag}-{pid}"));
        let _ = std::fs::remove_dir_all(&base);
        let repo = base.join("proj");
        let wt_parent = base.join("proj-wt");
        let room = wt_parent.join("feat-io");
        let state = base.join("state");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&wt_parent).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        git_fixture(&repo, &["init", "-q", "-b", "main"]);
        git_fixture(&repo, &["config", "user.name", "t"]);
        git_fixture(&repo, &["config", "user.email", "t@t"]);
        git_fixture(&repo, &["config", "commit.gpgsign", "false"]);
        std::fs::write(repo.join("README.md"), b"hello\n").unwrap();
        std::fs::write(repo.join("data.bin"), b"bytes\n").unwrap();
        if let Some(body) = gitattributes {
            std::fs::write(repo.join(".gitattributes"), body).unwrap();
        }
        git_fixture(&repo, &["add", "."]);
        git_fixture(&repo, &["commit", "-q", "-m", "init"]);
        git_fixture(&repo, &["worktree", "add", "-q", "-b", "lane/feat-io", room.to_str().unwrap(), "HEAD"]);
        (base, repo, room, state)
    }

    #[test]
    fn part13m_retire_snapshot_fail_closes_on_lfs_attrs_from_all_sources() {
        let st = Settings::from_values(&serde_json::Map::new()).unwrap();
        // 1. Tracked .gitattributes with direct filter=lfs
        {
            let (base, repo, room, state) = make_linked_room("tracked-lfs", Some("*.bin filter=lfs\n"));
            let cx = Cx::new(&st, &state);
            let want = Want { kind: kind(&repo, &room).unwrap(), phantom: false, lease_lock: None };
            let got = snapshot(&cx, &repo, &room, &want);
            let _ = std::fs::remove_dir_all(&base);
            assert!(got.as_ref().is_err_and(|k| k.why().contains("LFS attributes are unsupported")), "tracked .gitattributes: {got:?}");
        }
        // 2. Tracked .gitattributes with filter=LFS via macro [attr]
        {
            let (base, repo, room, state) = make_linked_room("macro-lfs", Some("[attr]mybin filter=LFS\n*.bin mybin\n"));
            let cx = Cx::new(&st, &state);
            let want = Want { kind: kind(&repo, &room).unwrap(), phantom: false, lease_lock: None };
            let got = snapshot(&cx, &repo, &room, &want);
            let _ = std::fs::remove_dir_all(&base);
            assert!(got.as_ref().is_err_and(|k| k.why().contains("LFS attributes are unsupported")), "macro .gitattributes: {got:?}");
        }
        // 3. $COMMON/info/attributes with uppercase value filter=LFS
        {
            let (base, repo, room, state) = make_linked_room("info-lfs", None);
            std::fs::write(repo.join(".git/info/attributes"), "*.bin filter=LFS\n").unwrap();
            let cx = Cx::new(&st, &state);
            let want = Want { kind: kind(&repo, &room).unwrap(), phantom: false, lease_lock: None };
            let got = snapshot(&cx, &repo, &room, &want);
            let _ = std::fs::remove_dir_all(&base);
            assert!(got.as_ref().is_err_and(|k| k.why().contains("LFS attributes are unsupported")), "info/attributes: {got:?}");
        }
        // 4. core.attributesFile pointing to an external file with filter=lfs
        {
            let (base, repo, room, state) = make_linked_room("core-attr-lfs", None);
            let ext = base.join("custom-attributes");
            std::fs::write(&ext, "*.bin filter=lfs\n").unwrap();
            git_fixture(&repo, &["config", "core.attributesFile", ext.to_str().unwrap()]);
            let cx = Cx::new(&st, &state);
            let want = Want { kind: kind(&repo, &room).unwrap(), phantom: false, lease_lock: None };
            let got = snapshot(&cx, &repo, &room, &want);
            let _ = std::fs::remove_dir_all(&base);
            assert!(got.as_ref().is_err_and(|k| k.why().contains("LFS attributes are unsupported")), "core.attributesFile: {got:?}");
        }
        // 5. Symlinked $COMMON/info/attributes pointing to filter=lfs fails closed (falls back to check-attr)
        {
            let (base, repo, room, state) = make_linked_room("symlink-info-lfs", None);
            let target = base.join("real-attrs");
            std::fs::write(&target, "*.bin filter=lfs\n").unwrap();
            std::os::unix::fs::symlink(&target, repo.join(".git/info/attributes")).unwrap();
            let cx = Cx::new(&st, &state);
            let want = Want { kind: kind(&repo, &room).unwrap(), phantom: false, lease_lock: None };
            let got = snapshot(&cx, &repo, &room, &want);
            let _ = std::fs::remove_dir_all(&base);
            assert!(got.as_ref().is_err_and(|k| k.why().contains("LFS attributes are unsupported")), "symlink info/attributes: {got:?}");
        }
    }

    #[test]
    fn notice_index_accepts_sparse_and_empty_indexes() {
        let (base, _, room, _) = make_linked_room("notice-index", None);
        let admin = crate::vcs::gitdir_of(&room).unwrap();
        git_fixture(&room, &["sparse-checkout", "set", "--no-cone", "/absent"]);
        assert!(!room.join("README.md").exists());
        assert!(notice_index(&admin, 100));
        git_fixture(&room, &["sparse-checkout", "disable"]);
        git_fixture(&room, &["read-tree", "--empty"]);
        assert!(notice_index(&admin, 100));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// danger: revert: retire::snapshot spawns ls-files -v --stage -z and --resolve-undo -z twice per room despite already reading admin/index
    #[test]
    fn retire_snapshot_reads_dirc_index_in_process_without_spawning_ls_files() {
        let st = Settings::from_values(&serde_json::Map::new()).unwrap();
        let (base, repo, room, state) = make_linked_room("dirc-fast", None);
        for i in 0..350 {
            std::fs::write(room.join(format!("src_{i:03}_long_filename_padding.txt")), b"x\n").unwrap();
        }
        git_fixture(&room, &["add", "."]);
        git_fixture(&room, &["commit", "-q", "-m", "many files"]);
        let cx = Cx::new(&st, &state);
        let want = Want { kind: kind(&repo, &room).unwrap(), phantom: false, lease_lock: None };
        let before_execs = crate::git::thread_git_execs();
        let got = snapshot(&cx, &repo, &room, &want);
        let execs = crate::git::thread_git_execs() - before_execs;
        // Also verify assume-unchanged still fails closed.
        git_fixture(&room, &["update-index", "--assume-unchanged", "README.md"]);
        let assumed = snapshot(&cx, &repo, &room, &want);
        let _ = std::fs::remove_dir_all(&base);
        assert!(got.is_ok(), "clean room snapshot must succeed: {got:?}");
        assert!(assumed.is_err_and(|k| k.why().contains("unsupported index flag")), "assume-unchanged must fail closed");
        // Without ls-files -v --stage -z and ls-files --resolve-undo -z, snapshot runs <= 7 git calls (was 9).
        assert!(execs <= 7, "DIRC v2/v3 index must avoid spawning ls-files -v --stage and --resolve-undo (ran {execs} git execs)");
    }

    #[test]
    fn retire_unheld_uses_points_at_instead_of_streaming_all_refs() {
        let st = Settings::from_values(&serde_json::Map::new()).unwrap();
        let (base, repo, room, state) = make_linked_room("unheld-points-at", None);
        let head = String::from_utf8(std::process::Command::new("git").args(["-C", repo.to_str().unwrap(), "rev-parse", "HEAD"]).output().unwrap().stdout).unwrap().trim().to_owned();
        std::fs::write(repo.join("README.md"), b"second\n").unwrap();
        git_fixture(&repo, &["add", "README.md"]);
        git_fixture(&repo, &["commit", "-q", "-m", "second"]);
        let other = String::from_utf8(std::process::Command::new("git").args(["-C", repo.to_str().unwrap(), "rev-parse", "HEAD"]).output().unwrap().stdout).unwrap().trim().to_owned();
        let mut packed = String::from("# pack-refs with: peeled fully-peeled sorted \n");
        for i in 0..2000 {
            packed.push_str(&format!("{other} refs/heads/bulk-{i:04}\n"));
        }
        std::fs::write(repo.join(".git/packed-refs"), packed.as_bytes()).unwrap();
        let unheld_oid = "1".repeat(40);
        let cx = Cx::new(&st, &state);
        let want = Want { kind: kind(&repo, &room).unwrap(), phantom: false, lease_lock: None };
        let mut snap = snapshot(&cx, &repo, &room, &want).unwrap();
        snap.fetched = vec![head.clone(), unheld_oid.clone()];
        let mark = fleetd_infra::proc::thread_read_mark();
        let got = unheld(&cx, &repo, &snap);
        let delta = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(0);
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(got.unwrap(), vec![unheld_oid]);
        assert!(delta < 8 * 1024, "unheld for 2 fetched OIDs must not stream all 2000 refs (< 8 KiB, got {delta} B)");
    }

    /// danger: release: retire::retire calls snapshot and recorded_homes twice per work.release, re-reading the multi-MiB admin/index and all seat JSON records cold every time
    #[test]
    fn retire_snapshot_and_recorded_homes_cache_settled_index_and_seat_records() {
        let st = Settings::from_values(&serde_json::Map::new()).unwrap();
        let (base, repo, room, state) = make_linked_room("settled-index-homes", None);
        for i in 0..1600 {
            std::fs::write(
                room.join(format!("mod_{i:04}_padding_path_segment_for_large_index.txt")),
                b"x\n",
            )
            .unwrap();
        }
        git_fixture(&room, &["add", "."]);
        git_fixture(&room, &["commit", "-q", "-m", "large index"]);

        // Seed 40 seat records (~160 KiB total) under state/fleetd-front/seats.
        let seats_dir = state.join("fleetd-front").join("seats");
        std::fs::create_dir_all(&seats_dir).unwrap();
        let pad = "p".repeat(3800);
        for i in 0..40 {
            let rec = serde_json::json!({
                "seat": format!("seat-{i:02}"),
                "worktree": format!("/tmp/no-such-wt-{i:02}"),
                "pad": pad,
            });
            std::fs::write(seats_dir.join(format!("seat-{i:02}.json")), rec.to_string()).unwrap();
        }

        let _clock = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
        let cx = Cx::new(&st, &state);
        let want = Want { kind: kind(&repo, &room).unwrap(), phantom: false, lease_lock: None };

        // 1. Warm snapshot reuses settled parsed index + sha256 digest without re-reading admin/index.
        let snap1 = snapshot(&cx, &repo, &room, &want).expect("1st snapshot");
        let index_len = std::fs::metadata(snap1.admin.join("index")).unwrap().len();
        assert!(index_len >= 120 * 1024, "index fixture must exceed 120 KiB, got {index_len}");
        let m_snap = fleetd_infra::proc::thread_read_mark();
        let snap2 = snapshot(&cx, &repo, &room, &want).expect("2nd snapshot");
        let snap_delta = fleetd_infra::proc::thread_read_delta(m_snap).unwrap_or(0);
        assert_eq!(snap1, snap2, "cached snapshot must match cold snapshot exactly");
        assert!(
            snap_delta < index_len / 2,
            "2nd settled snapshot must not re-read {index_len}-byte admin/index (read {snap_delta} B)"
        );

        // 2. Warm recorded_homes hits filecache across repeated not_a_home passes.
        let homes1 = recorded_homes(&state).expect("1st recorded_homes");
        assert_eq!(homes1.len(), 40);
        let m_homes = fleetd_infra::proc::thread_read_mark();
        for _ in 0..5 {
            let homes = recorded_homes(&state).expect("warm recorded_homes");
            assert_eq!(homes.len(), 40);
        }
        let homes_delta = fleetd_infra::proc::thread_read_delta(m_homes).unwrap_or(0);
        assert!(
            homes_delta < 64 * 1024,
            "5 warm recorded_homes calls over 160 KiB of seat records read {homes_delta} B (expected < 64 KiB)"
        );

        // 4. Invalidation: mutating index changes digest; editing seat record updates homes.
        std::fs::write(room.join("extra_new_file.txt"), b"changed\n").unwrap();
        git_fixture(&room, &["add", "extra_new_file.txt"]);
        git_fixture(&room, &["commit", "-q", "-m", "mutate index"]);
        let snap3 = snapshot(&cx, &repo, &room, &want).expect("3rd snapshot after commit");
        assert_ne!(snap3.digests[2], snap1.digests[2], "index digest must update after index mutation");

        let updated = serde_json::json!({"seat": "seat-00", "worktree": room.to_string_lossy()});
        std::fs::write(seats_dir.join("seat-00.json"), updated.to_string()).unwrap();
        let homes_after = recorded_homes(&state).expect("recorded_homes after edit");
        assert!(
            home_of_a_seat(&homes_after, &room).is_some(),
            "edited seat record must immediately protect room"
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
