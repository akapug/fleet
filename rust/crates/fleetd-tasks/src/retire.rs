//! A room goes only when nothing in it can be lost. [`snapshot`] reads the room whole: it must be a linked worktree of
//! this repository at a managed place, on no git operation, with no lock but the one its caller's lease names, a clean
//! index and tree, no submodule, LFS or content filter, and no ignored file but a regenerable cache; every commit its
//! private HEAD reflog and ORIG_HEAD name is a root, and every resolve-undo blob. A commit only FETCH_HEAD names is a root
//! unless a branch or a remote's branch here points at it: a plain `git fetch` lists every branch the remote has, and
//! those commits are the repository's, not the room's. Any answer that does not read keeps the room (UNKNOWN is never
//! clean). [`retire`] then writes a durable intent beneath the state root, pins every root under `work.gc_rescue_namespace` in one ref transaction, reads the room again and checks the pins, lets the
//! caller check its custody once more, removes the checkout with git's own unforced `worktree remove`, and writes the
//! completion receipt. Branches, the common store and the pins stay; a room that fails any step is kept with the reason
//! and the command that inspects it.

use crate::git::{Git, How};
use crate::settings::Settings;
use crate::vcs::shlex_join;
use fleetd_infra::crypto::{hex_encode, random_bytes, sha256_hex};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub(crate) const ADMIN_PLAIN: [&str; 3] = ["COMMIT_EDITMSG", "FETCH_HEAD", "MERGE_RR"];
pub(crate) const ADMIN_FIXED: [&str; 8] = ["HEAD", "index", "gitdir", "commondir", "logs", "ORIG_HEAD", "refs", "config.worktree"];
pub(crate) const STORE_LOCKS: [&str; 5] = ["index.lock", "HEAD.lock", "config.lock", "packed-refs.lock", "shallow.lock"];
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
        let bound = self.st.retire.output_bytes;
        if stdin.is_some_and(|s| s.len() as u64 > bound && !index_sized(args)) {
            return unknown(format!("{} input allowance exhausted (work.proposal_output_bytes)", args[0]));
        }
        let ran = self.git.call(cwd, args, How { stdin, raw: true, read: true, unset: &crate::vcs::SELECTION_ENV, env: &OBSERVATION_ENV });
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
    /// When set, a room sits one level deeper, in a child of `area` whose name starts with this (break glass's
    /// per-call temp parent), not in `area` itself.
    pub nested: Option<&'static str>,
}

impl Lifecycle {
    fn new(name: &'static str, area: PathBuf, nested: Option<&'static str>) -> Lifecycle {
        Lifecycle { name, area: std::fs::canonicalize(&area).unwrap_or(area), nested }
    }

    /// Whether `room` is one of this lifecycle's rooms.
    pub fn holds(&self, room: &Path) -> bool {
        let Some(parent) = room.parent() else { return false };
        match self.nested {
            None => parent == self.area,
            Some(prefix) => {
                parent.parent() == Some(self.area.as_path())
                    && parent.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(prefix))
            }
        }
    }
}

/// The resident follower's pinned harness checkouts sit here under its state dir (go/staging/follow.go `pinnedHarness`:
/// `filepath.Join(cfg.Path("STAGING_FOLLOW_STATE"), "harness", rev)`).
pub const RESIDENT_HARNESS_DIR: &str = "harness";
/// The staging defaults file, the one source of `STAGING_FOLLOW_STATE`'s default (go/staging/settings.go embeds it).
const STAGING_SETTINGS: &str = include_str!("../../../../go/staging/settings.env");
pub const LAND_QUEUE_NAME: &str = "current-land";
pub const CATCHUP_NAME: &str = "current-catchup";
pub const RELEASE_SCRATCH_KEY: &str = "release.follow.scratch";

/// A default the staging settings file names for `key` (`KEY=value` at the start of a line), if any.
pub fn staging_default(key: &str) -> Option<String> {
    STAGING_SETTINGS.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('=').map(str::to_owned)).filter(|v| !v.is_empty())
}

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
    let state = set("XDG_STATE_HOME").map(PathBuf::from).or_else(|| home.as_deref().map(|h| Path::new(h).join(".local").join("state")));
    let rooms = PathBuf::from(format!("{}-wt", root.display()));
    let mut out = vec![
        // As in work::room, a parked seat owns its checkout even on a lane branch or detached HEAD.
        Lifecycle::new("seat", rooms.join("seats"), None),
        Lifecycle::new("landfast", rooms.join("landfast"), None),
        Lifecycle::new("harness", root.join(".claude").join("worktrees"), None),
    ];
    if let Some(follow) = set("STAGING_FOLLOW_STATE").or_else(|| staging_default("STAGING_FOLLOW_STATE")) {
        out.push(Lifecycle::new("resident-follow", tilde(&follow).join(RESIDENT_HARNESS_DIR), None));
    }
    if let Some(scratch) = release_scratch(global, &tilde) {
        out.push(Lifecycle::new("release-follow", scratch, None));
    }
    if let Some(q) = set("LAND_QUEUE_DIR").map(PathBuf::from).or_else(|| state.as_ref().map(|s| s.join(LAND_QUEUE_NAME))) {
        out.push(Lifecycle::new("land-queue", q, None));
    }
    if let Some(c) = set("CATCHUP_STATE").map(PathBuf::from).or_else(|| state.as_ref().map(|s| s.join(CATCHUP_NAME))) {
        out.push(Lifecycle::new("catchup", c, None));
    }
    let tmp = set("TMPDIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    out.push(Lifecycle::new("break-glass", tmp, Some(fleetd_chat::ackbreakglass::TREE_PARENT_PREFIX)));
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
    /// Commits only the room's FETCH_HEAD names. Each is the repository's while a branch points at it ([`unheld`]).
    pub fetched: Vec<String>,
    pub lease_lock: Option<(u64, u64, i64)>,
    /// Only an explicit, non-park work release sets this. Never serialized in the intent.
    pub(crate) superseded_by: Option<String>,
    identity: Vec<Option<(u64, u64, u32)>>,
    digests: Vec<String>,
    intent_dir: PathBuf,
    extents: Vec<PathBuf>,
    namespace: String,
}

impl Snap {
    fn json(&self) -> Value {
        json!({"path": self.path, "name": self.name, "admin": self.admin, "common": self.common, "phantom": self.phantom,
            "head": self.head, "branch": self.branch, "roots": self.roots, "blob_roots": self.blob_roots,
            "rescue_namespace": self.namespace, "digests": self.digests, "intent_directory": self.intent_dir})
    }

    fn prefix(&self) -> String {
        format!("{}/{}/", self.namespace.trim_end_matches('/'), self.name)
    }

    fn pins(&self) -> Vec<(String, String)> {
        self.roots.iter().chain(&self.blob_roots).map(|tip| (format!("{}{tip}", self.prefix()), tip.clone())).collect()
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

/// Where intents and receipts go: `<state root>/<work.gc_intent_dir>/<sha256 of the common store>`.
fn intent_dir(cx: &Cx, common: &Path) -> PathBuf {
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

pub(crate) fn oid(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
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
    let read = |args: &[&str], stdin: Option<&[u8]>, missing: bool| -> Result<Option<String>, Keep> {
        let mut words: Vec<&str> = if want.phantom { vec![git_dir.as_str()] } else { Vec::new() };
        words.extend_from_slice(args);
        cx.read(here, &words, stdin, missing)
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
    let listed = cx.git.call(root, &["worktree", "list", "--porcelain", "-z"], How { raw: true, read: true, ..How::default() });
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
    for (marker, _) in crate::board::OP_MARKERS {
        match std::fs::symlink_metadata(admin.join(marker)) {
            Ok(_) => return unknown("operation in progress; checkout state is not disposable"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io(e)),
        }
    }
    let rules = admin_entries(&admin, lock.is_some(), want.lease_lock.map(|_| caps.output_bytes))?;
    for (dir, allowed) in [("refs", None), ("logs", Some("HEAD"))] {
        match std::fs::symlink_metadata(admin.join(dir)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io(e)),
            Ok(m) if !m.is_dir() => return unknown(format!("unsupported per-worktree metadata alias: {dir}")),
            Ok(_) => {
                for entry in std::fs::read_dir(admin.join(dir)).map_err(io)? {
                    let entry = entry.map_err(io)?;
                    if Some(entry.file_name().to_string_lossy().as_ref()) != allowed {
                        return unknown("unsupported per-worktree refs or reflogs");
                    }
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
    let (config_bytes, sparse) = private_config(cx, &admin, rules.is_some(), &read)?;
    let head = text(&["rev-parse", "--verify", "HEAD^{commit}"])?.trim().to_owned();
    if !(oid(&head, 40) || oid(&head, 64)) {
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
            return unknown("submodule/gitlink content is unsupported");
        }
        names.push(name.to_owned());
    }
    if !skipped.is_empty() {
        sparse_paths(path, &skipped, &read)?;
    }
    if names.len() as u64 > caps.index_entry_cap {
        return unknown("index inventory allowance exhausted (work.proposal_index_entry_cap)");
    }
    let undo = text(&["ls-files", "--resolve-undo", "-z"])?;
    let (mut blob_roots, mut seen) = (BTreeSet::new(), BTreeSet::new());
    for (n, entry) in nul_records(&undo, "resolve-undo inventory")?.into_iter().enumerate() {
        if n as u64 >= caps.index_entry_cap {
            return unknown("resolve-undo inventory allowance exhausted (work.proposal_index_entry_cap)");
        }
        let (meta, name) = entry.split_once('\t').unwrap_or((entry, ""));
        let f: Vec<&str> = meta.split(' ').collect();
        let fine = f.len() == 3 && ["100644", "100755", "120000"].contains(&f[0]) && oid(f[1], head.len())
            && ["1", "2", "3"].contains(&f[2]) && !name.is_empty() && !name.starts_with('/') && clean_parts(name);
        if !fine {
            return unknown("unsupported resolve-undo mode, stage, oid or path");
        }
        if !seen.insert((name.to_owned(), f[2].to_owned())) {
            return unknown("duplicate resolve-undo path/stage");
        }
        blob_roots.insert(f[1].to_owned());
    }
    if !blob_roots.is_empty() {
        root_types(&blob_roots, "blob", &read)?;
    }
    let exists = |p: PathBuf| std::fs::symlink_metadata(p).is_ok();
    if names.iter().any(|n| n == ".gitmodules") || exists(path.join(".gitmodules")) {
        return unknown("submodule metadata is unsupported");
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
        return unknown("LFS material/configuration is unsupported");
    }
    if has_filter_cfg {
        return unknown("configured content filters are unsupported for linked retirement");
    }
    if want.phantom {
        if !text(&["diff-index", "--cached", "--no-ext-diff", "--no-textconv", "--raw", "-z", &head, "--"])?.is_empty() {
            return unknown("phantom index differs from its preserved HEAD; staged roots retained");
        }
    } else {
        if !text(&["status", "--porcelain=v2", "-z", "--untracked-files=all", "--ignore-submodules=all"])?.is_empty() {
            return Err(Keep::Refused("dirty", "dirty index, worktree or untracked material; never rescue-committed".into()));
        }
        keepsakes(cx, path)?;
    }
    if !names.is_empty() && needs_filter_attr_check(path, &admin, &common, &names, want.phantom, has_core_attr, caps.output_bytes) {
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
                return unknown("LFS attributes are unsupported");
            }
        }
    }
    let (roots, fetched, log, original) = roots_of(cx, &admin, &head)?;
    if (roots.len() + blob_roots.len()) as u64 > caps.record_cap {
        return unknown("worktree root inventory allowance exhausted");
    }
    root_types(&roots.union(&fetched).cloned().collect(), "commit", &read)?;
    let index = read_small(&admin.join("index"), caps.index_entry_cap.saturating_mul(8192), false)
        .map_err(|e| Keep::Unknown(format!("index: {}", crate::text::strerror(&e))))?;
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
        fetched: fetched.into_iter().collect(),
        lease_lock: lock,
        superseded_by: None,
        identity: ids,
        digests: vec![sha256_hex(&config_bytes), rules_digest, sha256_hex(&index), sha256_hex(&log), sha256_hex(&original)],
        intent_dir: extents.last().cloned().unwrap_or_default(),
        extents,
        namespace: caps.rescue_namespace.clone(),
    })
}

/// The ignored files a removal would delete: only regenerable caches (`work.regenerable_ignored`,
/// `work.regenerable_suffixes`); anything else is a keepsake no branch holds.
fn keepsakes(cx: &Cx, path: &Path) -> Result<(), Keep> {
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
    Ok(())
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
        let (old, new) = reflog_line(line, head.len()).ok_or_else(|| Keep::Unknown("HEAD reflog has an unreadable record".into()))?;
        roots.extend([old, new].into_iter().filter(|o| *o != zero));
    }
    let original = small(&admin.join("ORIG_HEAD"), caps.output_bytes)?.unwrap_or_default();
    let named = String::from_utf8_lossy(&original).trim().to_owned();
    if !named.is_empty() {
        if !oid(&named, head.len()) {
            return unknown("unsupported per-worktree ORIG_HEAD");
        }
        roots.insert(named);
    }
    let fetched = small(&admin.join("FETCH_HEAD"), caps.output_bytes)?.unwrap_or_default();
    let fetched = String::from_utf8_lossy(&fetched);
    if !fetched.is_empty() && !fetched.ends_with('\n') {
        return unknown("FETCH_HEAD is truncated");
    }
    let mut only_fetched = BTreeSet::new();
    for line in fetched.lines() {
        let mut fields = line.splitn(3, '\t');
        match (fields.next(), fields.next(), fields.next()) {
            (Some(o), Some("" | "not-for-merge"), Some(_)) if oid(o, head.len()) => {
                only_fetched.insert(o.to_owned());
            }
            _ => return unknown("FETCH_HEAD has an unreadable record"),
        }
    }
    let only_fetched = only_fetched.difference(&roots).cloned().collect();
    Ok((roots, only_fetched, log, original))
}

/// The fetched commits no branch and no remote's branch here points at now: those the room alone may hold.
fn unheld(cx: &Cx, root: &Path, snap: &Snap) -> Result<Vec<String>, Keep> {
    if snap.fetched.is_empty() {
        return Ok(Vec::new());
    }
    let held = cx.text(root, &["for-each-ref", "--format=%(objectname)", "refs/heads", "refs/remotes"])?;
    let held: BTreeSet<&str> = held.lines().collect();
    Ok(snap.fetched.iter().filter(|tip| !held.contains(tip.as_str())).cloned().collect())
}

/// One raw HEAD reflog line's two ids (git omits the tab and message when the message is empty).
pub(crate) fn reflog_line(line: &str, len: usize) -> Option<(String, String)> {
    let header = line.split('\t').next()?;
    let (old, rest) = header.split_at_checked(len)?;
    let (new, rest) = rest.strip_prefix(' ')?.split_at_checked(len)?;
    let (who, zone) = rest.strip_prefix(' ')?.rsplit_once(' ')?;
    let (who, stamp) = who.rsplit_once(' ')?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let zone_ok = zone.len() == 5 && zone.starts_with(['+', '-']) && digits(&zone[1..]);
    let fine = oid(old, len) && oid(new, len) && zone_ok && digits(stamp.trim_start_matches('-')) && who.ends_with('>') && who.contains('<');
    fine.then(|| (old.to_owned(), new.to_owned()))
}

fn admin_entries(admin: &Path, lease_locked: bool, sparse_limit: Option<u64>) -> Result<Option<Vec<u8>>, Keep> {
    let mut rules = None;
    for entry in std::fs::read_dir(admin).map_err(io)? {
        let entry = entry.map_err(io)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if let (true, Some(limit)) = (name == "info", sparse_limit) {
            for child in std::fs::read_dir(entry.path()).map_err(io)? {
                let child = child.map_err(io)?;
                if child.file_name() != "sparse-checkout" {
                    return unknown(format!("unsupported per-worktree info child: {}", child.file_name().to_string_lossy()));
                }
            }
            rules = Some(read_small(&entry.path().join("sparse-checkout"), limit, true).map_err(io)?);
        } else if !(ADMIN_FIXED.contains(&name.as_str()) || ADMIN_PLAIN.contains(&name.as_str()) || (lease_locked && name == "locked")) {
            return unknown(format!("unsupported per-worktree root/state or lock: {name}"));
        } else if ADMIN_PLAIN.contains(&name.as_str()) {
            let meta = std::fs::symlink_metadata(entry.path()).map_err(io)?;
            if !meta.is_file() || meta.nlink() != 1 {
                return unknown(format!("unsupported per-worktree {name} alias/type"));
            }
        }
    }
    Ok(rules)
}

type Reader<'r> = dyn Fn(&[&str], Option<&[u8]>, bool) -> Result<Option<String>, Keep> + 'r;

fn private_config(cx: &Cx, admin: &Path, has_rules: bool, read: &Reader) -> Result<(Vec<u8>, bool), Keep> {
    let file = admin.join("config.worktree");
    let raw = match read_small(&file, cx.st.retire.output_bytes, true) {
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
            return unknown("sparse-checkout rules lack applicable per-worktree configuration");
        }
    }
    let active = sparse.get("core.sparsecheckout").is_some_and(|v| v == "true");
    Ok((raw.unwrap_or_default(), active))
}

fn sparse_paths(path: &Path, skipped: &[String], read: &Reader) -> Result<(), Keep> {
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
    let mut dir = snap.intent_dir.clone();
    let mut doc = json!({"schema": SCHEMA, "phase": phase, "ts": crate::clock::iso(crate::clock::now()), "snapshot": snap.json(), "refs": refs});
    // Index just these completions by full HEAD. Keep each receipt immutable without making a
    // prompt enumerate every retirement the store has ever seen.
    if let ("completed", Some(seat)) = (phase, &snap.superseded_by) {
        doc["disposition"] = json!("superseded");
        doc["seat"] = json!(seat);
        dir.push(&snap.head);
    }
    std::fs::create_dir_all(&dir).map_err(|e| Keep::Unknown(format!("intent journal: {}", crate::text::strerror(&e))))?;
    if real(&dir)? != dir {
        return unknown("intent journal changed after observation");
    }
    let name = format!("{phase}-{}.json", hex_encode(&random_bytes::<16>().map_err(io)?));
    let mut bytes = fleetd_infra::json::encode(&doc).map_err(|e| Keep::Unknown(e.to_string()))?;
    bytes.push(b'\n');
    fleetd_infra::fs::replace_atomic(&dir.join(&name), &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|e| Keep::Unknown(format!("intent journal: {e}")))?;
    Ok(dir.join(name))
}

/// Positive evidence only: a release, not an intent, by the seat that owes this exact conflict.
/// Read only the candidate heads within the existing retirement bounds.
/// Unread, legacy, oversized or ambiguous evidence leaves the duty outstanding.
pub fn superseded_conflicts(
    state: &Path,
    common: &Path,
    seat: &str,
    conflicts: &BTreeMap<(&str, &str), i64>,
    now: f64,
) -> BTreeSet<(String, String)> {
    let mut settled = BTreeSet::new();
    if conflicts.is_empty() || seat.is_empty() {
        return settled;
    }
    let Ok(st) = Settings::load(state) else { return settled };
    let Ok(dir) = real(&intent_dir(&Cx::new(&st, state), common)) else { return settled };
    let heads: BTreeSet<_> = conflicts.keys().map(|(_, head)| *head).collect();
    let cap = st.retire.record_cap as usize;
    let entries = heads.into_iter().take(cap).filter_map(|head| {
        if !matches!(head.len(), 40 | 64) || !oid(head, head.len()) {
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
        if !oid(nonce, 32) {
            continue;
        }
        let Ok(bytes) = read_small(&entry.path(), remaining, true) else { continue };
        remaining -= bytes.len() as u64;
        let Ok(doc) = fleetd_infra::json::decode_strict(&bytes) else { continue };
        let snap = &doc["snapshot"];
        if doc["schema"] != SCHEMA || doc["phase"] != "completed" || doc["disposition"] != "superseded" || doc["seat"] != seat
            || snap["head"] != head || snap["phantom"] != false || snap["common"].as_str().map(Path::new) != Some(common)
            || snap["intent_directory"].as_str().map(Path::new) != Some(dir.as_path()) {
            continue;
        }
        let Some(lane) = snap["branch"].as_str().and_then(|s| s.strip_prefix("refs/heads/")) else { continue };
        let Some(&conflict) = conflicts.get(&(lane, head)) else { continue };
        let Some(stamp) = doc["ts"].as_str() else { continue };
        let Some(at) = crate::clock::parse_stamp(stamp) else { continue };
        if at > conflict as f64 && at <= now && crate::clock::iso(at) == stamp {
            settled.insert((lane.to_owned(), head.to_owned()));
        }
    }
    settled
}

fn pins_now(cx: &Cx, root: &Path, snap: &Snap) -> Result<BTreeMap<String, (String, String)>, Keep> {
    let raw = cx.text(root, &["for-each-ref", "--format=%(refname)%00%(objectname)%00%(symref)", &snap.prefix()])?;
    if !raw.is_empty() && !raw.ends_with('\n') {
        return unknown("local rescue ref inventory is truncated");
    }
    let mut out = BTreeMap::new();
    for line in raw.lines() {
        let f: Vec<&str> = line.split('\0').collect();
        if f.len() != 3 || !f[0].starts_with(&snap.prefix()) || out.contains_key(f[0]) {
            return unknown("local rescue ref inventory is not bound to its namespace");
        }
        out.insert(f[0].to_owned(), (f[1].to_owned(), f[2].to_owned()));
    }
    Ok(out)
}

fn pin(cx: &Cx, root: &Path, snap: &Snap) -> Result<Vec<String>, Keep> {
    if !snap.namespace.starts_with("refs/rescue/") {
        return unknown("work.gc_rescue_namespace must remain below refs/rescue/");
    }
    let Some((first, _)) = snap.pins().into_iter().next() else {
        return Ok(Vec::new()); // the caller read every root as held elsewhere
    };
    cx.text(root, &["check-ref-format", &first]).map_err(|_| Keep::Unknown("invalid local preservation ref prefix".into()))?;
    let existing = pins_now(cx, root, snap)?;
    let mut lines = vec!["start".to_owned()];
    for (name, tip) in snap.pins() {
        let verb = match existing.get(&name) {
            Some((at, sym)) if at != &tip || !sym.is_empty() => {
                return unknown(format!("symbolic or wrong-target local rescue ref collision: {name}"))
            }
            Some(_) => "verify",
            None if std::fs::symlink_metadata(snap.common.join(&name)).is_ok() => {
                return unknown(format!("unreadable or symbolic local rescue ref collision: {name}"))
            }
            None => "create",
        };
        lines.extend(["option no-deref".to_owned(), format!("{verb} {name} {tip}")]);
    }
    lines.extend(["prepare".to_owned(), "commit".to_owned()]);
    let payload = lines.join("\n") + "\n";
    if payload.len() as u64 > cx.st.retire.output_bytes {
        return unknown("local rescue transaction input allowance exhausted");
    }
    let how = How { stdin: Some(payload.as_bytes()), unset: &crate::vcs::SELECTION_ENV, ..How::default() };
    let ran = cx.git.call(root, &["update-ref", "--stdin"], how);
    if !ran.ok() {
        let why = if ran.err.is_empty() { "local rescue transaction outcome UNKNOWN".to_owned() } else { ran.err };
        return Err(Keep::Refused("preservation-unknown", why));
    }
    Ok(snap.pins().into_iter().map(|(name, _)| name).collect())
}

fn verify(cx: &Cx, root: &Path, snap: &Snap) -> Result<(), Keep> {
    let now = pins_now(cx, root, snap)?;
    for (name, tip) in snap.pins() {
        if now.get(&name) != Some(&(tip, String::new())) {
            return unknown(format!("local rescue ref changed before removal: {name}"));
        }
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
        let seen = before.insert(observe()?).clone();
        let snap = before.insert(Snap { roots: [seen.roots.clone(), unheld(cx, root, &seen)?].concat(), ..seen.clone() }).clone();
        if (snap.roots.len() + snap.blob_roots.len()) as u64 > cx.st.retire.record_cap {
            return unknown("worktree root inventory allowance exhausted (work.proposal_record_cap)");
        }
        record(&snap, "intent", &[])?;
        let refs = pin(cx, root, &snap)?;
        if observe()? != seen {
            return unknown("checkout identity, state or roots changed after local pins");
        }
        if unheld(cx, root, &seen)?.iter().any(|tip| !snap.roots.contains(tip)) {
            return unknown("a branch that held a fetched commit moved after local pins; release it again");
        }
        verify(cx, root, &snap)?;
        if extents(cx, &snap.path, &snap.admin, &snap.common, snap.phantom)? != snap.extents {
            return unknown("retained storage placement changed after observation");
        }
        last(&snap)?;
        // The last custody check can outlive the second snapshot. Git's unforced
        // worktree removal protects ordinary edits, but not ignored files.
        if !snap.phantom {
            keepsakes(cx, &snap.path)?;
        }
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
                refs.join(", ")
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

/// The processes working in `path` by their cwd (one /proc pass, the board's census); Err is a census that did not read.
pub fn occupants(path: &Path) -> Result<Vec<String>, Keep> {
    let key = path.to_string_lossy().into_owned();
    let (found, read) = crate::board::occupants(&[key.as_str()]);
    if !read {
        return unknown("occupancy UNKNOWN (process census unreadable)");
    }
    Ok(found.get(&key).cloned().unwrap_or_default())
}

/// Whether this resident runs from inside `path`: removing it would pull the binary out from under the front. A path
/// that does not resolve answers yes, which keeps the room.
pub fn runs_from(path: &Path) -> bool {
    match (std::env::current_exe().and_then(std::fs::canonicalize), std::fs::canonicalize(path)) {
        (Ok(exe), Ok(room)) => exe.starts_with(room),
        _ => true,
    }
}

pub fn remove_room(cx: &Cx, root: &Path, snap: &Snap, reason: Option<&str>) -> Result<(), String> {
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
    let ran = cx.git.call(r, &["-c", "status.showUntrackedFiles=all", "worktree", "remove", &p], how);
    if ran.ok() {
        return Ok(());
    }
    let mut why = if ran.err.is_empty() { "native removal refused".to_owned() } else { ran.err };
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
    fn retire_read_small_handles_u64_max_limit_without_overflow() {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("g5-retire-w2-max-{pid}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("small.txt");
        std::fs::write(&path, b"hello").unwrap();
        let got = read_small(&path, u64::MAX, false);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(got.ok().as_deref(), Some(&b"hello"[..]));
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

    fn git_reap_count(subcmd: &str) -> u64 {
        fleetd_infra::child::reaped_children()
            .into_iter()
            .filter(|(prog, sub, ..)| prog == "git" && sub == subcmd)
            .map(|(_, _, n, ..)| n)
            .sum()
    }

    #[test]
    fn part13m_retire_snapshot_skips_redundant_check_attr_and_batches_git_reads() {
        const CHILD: &str = "FLEETD_TEST_P13M_RETIRE_COUNT";
        if std::env::var_os(CHILD).is_none() {
            let ran = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "retire::hardening_w2_tests::part13m_retire_snapshot_skips_redundant_check_attr_and_batches_git_reads", "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let said = format!("{}{}", String::from_utf8_lossy(&ran.stdout), String::from_utf8_lossy(&ran.stderr));
            assert!(ran.status.success() && said.contains("1 passed"), "child failed:\n{said}");
            return;
        }
        let (base, repo, room, state) = make_linked_room("clean", Some("*.rs text eol=lf\n*.md text\n"));
        let st = Settings::from_values(&serde_json::Map::new()).unwrap();
        let cx = Cx::new(&st, &state);
        let want = Want { kind: kind(&repo, &room).unwrap(), phantom: false, lease_lock: None };
        let b_attr = git_reap_count("check-attr");
        let b_ls = git_reap_count("ls-files");
        let b_rp = git_reap_count("rev-parse");
        let b_cfg = git_reap_count("config");
        let snap = snapshot(&cx, &repo, &room, &want);
        let d_attr = git_reap_count("check-attr") - b_attr;
        let d_ls = git_reap_count("ls-files") - b_ls;
        let d_rp = git_reap_count("rev-parse") - b_rp;
        let d_cfg = git_reap_count("config") - b_cfg;
        let _ = std::fs::remove_dir_all(&base);
        assert!(snap.is_ok(), "clean room snapshot must succeed: {snap:?}");
        assert_eq!(d_attr, 0, "no filter attributes present: check-attr must be skipped, got {d_attr}");
        assert_eq!(d_ls, 3, "ls-files must batch -v and --stage (1 combined + 1 resolve-undo + 1 keepsakes = 3; was 4), got {d_ls}");
        assert!(d_rp <= 2, "rev-parse path checks must be batched (<=2 total with HEAD), got {d_rp}");
        assert!(d_cfg <= 1, "filter/attributes config checks must be batched (<=1), got {d_cfg}");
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
}
