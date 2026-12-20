
use crate::git::{Git, How, Ran};
use fleetd_infra::wait::{Signal, Waiter};
use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// What one answer rests on: a directory (any entry of it changing), one entry of a directory, or the
/// non-branch/non-remote sections of `<common>/config` (watching `<common>/config` via inotify and hashing only
/// sections outside `[branch ...]` and `[remote ...]` when `config` changes, failing closed on parse/include errors).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Dep {
    Dir(PathBuf),
    Entry(PathBuf, OsString),
    ConfigNonBranchRemote(PathBuf),
}

impl Dep {
    fn dir(&self) -> &Path {
        match self {
            Dep::Dir(d) | Dep::Entry(d, _) | Dep::ConfigNonBranchRemote(d) => d,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Bounds {
    /// `work.git_watch_max`: the most directories watched at once.
    pub watch_max: usize,
    /// `work.git_kept_s`: the longest an answer is served without being read again.
    pub kept_for: Duration,
    /// `work.git_kept_bytes`: the most output bytes kept.
    pub kept_bytes: usize,
    /// `bones.inotify_buffer_bytes`: one read of the kernel's queue.
    pub buffer: usize,
    /// `work.git_file_bytes`: the most of one repository file read in process (crate::gitfiles); 0 asks git every time.
    pub file_bytes: usize,
}

type Key = (PathBuf, Vec<String>, Option<Vec<u8>>);

struct Held {
    ran: Ran,
    deps: Vec<(Dep, u64, u64)>,
    /// The directories this answer claims (`Kept::claims`), given back when it goes.
    dirs: Vec<PathBuf>,
    /// The answer's top directories (none under another it rests on) and the inode each was watched at: a rename above
    /// them makes no event here, so a hit checks them.
    anchors: Vec<(PathBuf, (u64, u64))>,
    epoch: u64,
    at: Instant,
    size: usize,
}

/// The last armed inode at a path, and how many answers (including the read in flight) claim the path.
struct Claim {
    id: (u64, u64),
    users: usize,
}

enum Refuse {
    Capacity,
    Unwatchable,
    Gone,
}

struct Refusal {
    at: Instant,
    /// Only a capacity refusal retries early, and only above the headroom at its last attempt.
    retry_above: Option<usize>,
}

/// Content-filtered generation for `<common>/config` outside `[branch ...]` and `[remote ...]`.
/// Re-hashed ONLY when inotify reports an event on `(common, "config")`; fails closed (bumps `core_gen`)
/// whenever the file cannot be read, exceeds `file_bytes`, fails config parsing, or has `include.*`/`includeIf.*`.
struct ConfigCore {
    entry_gen: u64,
    digest: Option<[u8; 32]>,
    core_gen: u64,
}

pub struct Kept {
    waiter: Option<Waiter>,
    bounds: Bounds,
    /// A generation per watched directory (any event in it), per entry (an event naming it), and per directory itself
    /// (it went, or moved); an overflow moves `epoch`.
    dirs: HashMap<PathBuf, u64>,
    entries: HashMap<(PathBuf, OsString), u64>,
    selves: HashMap<PathBuf, u64>,
    /// Bounded by `claims` (removed when `common` has 0 remaining claims and cleared on `forget()`).
    config_core: HashMap<PathBuf, ConfigCore>,
    epoch: u64,
    /// Answer references, not live occupancy: `IN_IGNORED` can end a watch before its last answer is dropped.
    claims: HashMap<PathBuf, Claim>,
    refused: HashMap<Key, Refusal>,
    held: HashMap<Key, Held>,
    order: VecDeque<Key>,
    bytes: usize,
    /// Every git process this resident started for the board, for its own accounting.
    pub started: u64,
}

impl Kept {
    /// A kept-answer store; with no inotify at all every read runs live, as before.
    pub fn new(bounds: Bounds) -> Kept {
        Kept {
            waiter: Waiter::new(bounds.buffer).ok(),
            bounds,
            dirs: HashMap::new(),
            entries: HashMap::new(),
            selves: HashMap::new(),
            config_core: HashMap::new(),
            epoch: 0,
            claims: HashMap::new(),
            refused: HashMap::new(),
            held: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
            started: 0,
        }
    }

    pub fn set_bounds(&mut self, bounds: Bounds) {
        self.bounds = bounds;
    }

    /// Apply what the kernel queued, without waiting.
    fn drain(&mut self) {
        loop {
            let Some(waiter) = self.waiter.as_mut() else { return };
            let signals = match waiter.wait(Some(Duration::ZERO)) {
                Ok(s) => s,
                Err(_) => {
                    self.forget();
                    return;
                }
            };
            if signals.is_empty() {
                self.refresh_config_core();
                return;
            }
            for signal in signals {
                // IN_IGNORED has already removed the watch from the waiter's count. Invalidate the answers on it,
                // but leave their claim counts intact until they are dropped.
                match signal {
                    Signal::Dir { dir, name: Some(name), .. } => {
                        *self.dirs.entry(dir.clone()).or_default() += 1;
                        *self.entries.entry((dir, name)).or_default() += 1;
                    }
                    Signal::Dir { dir, name: None, .. } => {
                        *self.dirs.entry(dir.clone()).or_default() += 1;
                        *self.selves.entry(dir).or_default() += 1;
                    }
                    Signal::Overflow => self.forget(),
                    _ => {}
                }
            }
        }
    }

    /// Re-hash `<common>/config` outside `[branch ...]` and `[remote ...]` ONLY for common dirs whose `config`
    /// entry saw an inotify event since last check.
    fn refresh_config_core(&mut self) {
        let cap = self.bounds.file_bytes;
        for (common, state) in &mut self.config_core {
            let cur = self
                .entries
                .get(&(common.clone(), OsString::from("config")))
                .copied()
                .unwrap_or(0);
            if cur == state.entry_gen {
                continue;
            }
            let next = config_non_branch_remote_digest(common, cap);
            if next.is_none() || next != state.digest {
                state.core_gen = state.core_gen.wrapping_add(1);
            }
            state.digest = next;
            state.entry_gen = cur;
        }
    }

    /// Ensure `config_core` has a baseline digest for every `Dep::ConfigNonBranchRemote` in `deps`.
    fn prime_config_core(&mut self, deps: &[Dep]) {
        let cap = self.bounds.file_bytes;
        for dep in deps {
            let Dep::ConfigNonBranchRemote(common) = dep else { continue };
            let cur = self
                .entries
                .get(&(common.clone(), OsString::from("config")))
                .copied()
                .unwrap_or(0);
            self.config_core.entry(common.clone()).or_insert_with(|| ConfigCore {
                entry_gen: cur,
                digest: config_non_branch_remote_digest(common, cap),
                core_gen: 0,
            });
        }
    }

    /// Events were lost: every answer goes, and every watch with it, so the next read of each path arms it afresh at the
    /// inode it names then.
    fn forget(&mut self) {
        self.epoch += 1;
        if let Some(waiter) = self.waiter.as_mut() {
            for dir in self.claims.keys() {
                waiter.unwatch_dir(dir);
            }
        }
        self.claims.clear();
        self.config_core.clear();
        self.refused.clear();
        self.held.clear();
        self.order.clear();
        self.bytes = 0;
    }

    fn gens(&self, dep: &Dep) -> (u64, u64) {
        let own = match dep {
            Dep::Dir(d) => self.dirs.get(d).copied().unwrap_or(0),
            Dep::Entry(d, n) => self.entries.get(&(d.clone(), n.clone())).copied().unwrap_or(0),
            Dep::ConfigNonBranchRemote(d) => self.config_core.get(d).map_or(0, |c| c.core_gen),
        };
        (own, self.selves.get(dep.dir()).copied().unwrap_or(0))
    }

    /// Watch every dependency's directory and claim it. A refused read gives back its partial claims.
    fn claim(&mut self, deps: &[Dep]) -> Result<Vec<PathBuf>, Refuse> {
        let mut dirs: Vec<PathBuf> = deps.iter().map(|d| d.dir().to_path_buf()).collect();
        dirs.sort();
        dirs.dedup();
        for (at, dir) in dirs.iter().enumerate() {
            if let Err(reason) = self.arm(dir) {
                self.release(&dirs[..at]);
                return Err(reason);
            }
        }
        Ok(dirs)
    }

    /// Rest one more answer on `dir`, watched at the inode it names now.
    fn arm(&mut self, dir: &Path) -> Result<(), Refuse> {
        let waiter = self.waiter.as_mut().ok_or(Refuse::Unwatchable)?;
        let id = identity(dir).ok_or(Refuse::Gone)?;
        if let Some(claim) = self.claims.get_mut(dir) {
            if claim.id == id && waiter.watching(dir) {
                claim.users += 1;
                return Ok(());
            }
            // A different inode or a gap in coverage: old claims can still be released, but never served.
            waiter.unwatch_dir(dir);
            *self.selves.entry(dir.to_path_buf()).or_default() += 1;
        }
        if waiter.watch_count() >= self.bounds.watch_max {
            return Err(Refuse::Capacity);
        }
        waiter.watch_dir(dir).map_err(|e| match e.kind() {
            std::io::ErrorKind::StorageFull => Refuse::Capacity,
            _ => Refuse::Unwatchable,
        })?;
        let claim = self.claims.entry(dir.to_path_buf()).or_insert(Claim { id, users: 0 });
        claim.id = id;
        claim.users += 1;
        Ok(())
    }

    /// One answer no longer rests on `dirs`: a directory nothing rests on any more is unwatched.
    fn release(&mut self, dirs: &[PathBuf]) {
        for dir in dirs {
            let Some(claim) = self.claims.get_mut(dir) else { continue };
            claim.users -= 1;
            if claim.users == 0 {
                self.claims.remove(dir);
                self.config_core.remove(dir);
                if let Some(waiter) = self.waiter.as_mut() {
                    waiter.unwatch_dir(dir);
                }
            }
        }
    }

    /// Let go of one kept answer and the watches it held.
    fn drop_held(&mut self, key: &Key) {
        if let Some(gone) = self.held.remove(key) {
            self.bytes -= gone.size;
            self.release(&gone.dirs);
        }
    }

    /// Answers past `work.git_kept_s` go, oldest first (`order` is the order they were kept in), and so do refusals.
    fn expire(&mut self) {
        let kept_for = self.bounds.kept_for;
        while let Some(old) = self.order.front().cloned() {
            if self.held.get(&old).is_some_and(|h| h.at.elapsed() < kept_for) {
                break;
            }
            self.order.pop_front();
            self.drop_held(&old);
        }
        self.refused.retain(|_, refusal| refusal.at.elapsed() < kept_for);
    }

    fn watch_space(&self) -> Option<usize> {
        Some(self.bounds.watch_max.saturating_sub(self.waiter.as_ref()?.watch_count()))
    }

    fn prepare(&mut self, key: &Key, deps: impl FnOnce() -> Vec<Dep>) -> Option<(Vec<Dep>, Vec<PathBuf>)> {
        let free = self.watch_space()?;
        if self.refused.get(key).is_some_and(|r| r.retry_above.is_none_or(|then| free <= then)) {
            return None;
        }
        let deps = deps();
        let retry_above = match if deps.is_empty() { Err(Refuse::Unwatchable) } else { self.claim(&deps) } {
            Ok(dirs) => {
                self.refused.remove(key);
                return Some((deps, dirs));
            }
            Err(Refuse::Gone) => {
                self.refused.remove(key);
                return None;
            }
            // Measure after rollback, so a failed attempt cannot make itself eligible to walk again. Keep the
            // pre-attempt high-water mark too; repeated attempts in this TTL require strictly better headroom.
            Err(Refuse::Capacity) => Some(free.max(self.watch_space()?)),
            Err(Refuse::Unwatchable) => None,
        };
        self.refused.entry(key.clone()).or_insert_with(|| Refusal { at: Instant::now(), retry_above }).retry_above = retry_above;
        None
    }

    fn fresh(&self, held: &Held) -> bool {
        let Some(waiter) = self.waiter.as_ref() else { return false };
        held.epoch == self.epoch
            && held.at.elapsed() < self.bounds.kept_for
            && held.anchors.iter().all(|(dir, id)| identity(dir).as_ref() == Some(id))
            && held.deps.iter().all(|(dep, own, me)| waiter.watching(dep.dir()) && self.gens(dep) == (*own, *me))
    }

    /// One git call: the kept answer when nothing it rests on moved, else a run whose answer is kept when every
    /// dependency was watched before it began and none moved while it ran. `deps` is asked only on a miss, and a
    /// recent refusal reads live without walking again unless it was for capacity and there is more room now.
    pub fn run(&mut self, git: &Git, cwd: &Path, args: &[&str], deps: impl FnOnce() -> Vec<Dep>, how: How) -> Ran {
        self.drain();
        self.expire();
        let key: Key = (
            cwd.to_path_buf(),
            args.iter().map(|a| a.to_string()).chain([format!("raw={}", how.raw)]).collect(),
            how.stdin.map(<[u8]>::to_vec),
        );
        if let Some(held) = self.held.get(&key) {
            if self.fresh(held) {
                return held.ran.clone();
            }
        }
        let claim = self.prepare(&key, deps);
        if let Some((deps, _)) = &claim {
            self.prime_config_core(deps);
        }
        let before = claim.as_ref().map_or_else(Vec::new, |(deps, _)| {
            deps.iter().map(|d| {
                let (own, me) = self.gens(d);
                (d.clone(), own, me)
            }).collect()
        });
        let epoch = self.epoch;
        // A question the repository's own files answer is read here (crate::gitfiles); git is started for the rest.
        let ran = match crate::gitfiles::answer(cwd, args, how, self.bounds.file_bytes) {
            Some(read) => read,
            None => {
                self.started += 1;
                git.call(cwd, args, how)
            }
        };
        self.drain();
        if self.held.contains_key(&key) {
            self.drop_held(&key);
            self.order.retain(|k| k != &key);
        }
        let Some((deps, dirs)) = claim else { return ran };
        let anchors = anchors(&deps).into_iter().filter_map(|d| self.claims.get(&d).map(|claim| (d, claim.id))).collect();
        let held = Held { ran: ran.clone(), deps: before, dirs, anchors, epoch, at: Instant::now(), size: ran.out.len() + ran.err.len() };
        if !self.fresh(&held) {
            self.release(&held.dirs);
            return ran;
        }
        self.bytes += held.size;
        self.order.push_back(key.clone());
        self.held.insert(key, held);
        while self.bytes > self.bounds.kept_bytes {
            let Some(old) = self.order.pop_front() else { break };
            self.drop_held(&old);
        }
        ran
    }
}

/// A directory's (device, inode), never through a link.
fn identity(dir: &Path) -> Option<(u64, u64)> {
    std::fs::symlink_metadata(dir).ok().filter(|m| m.is_dir()).map(|m| (m.dev(), m.ino()))
}

/// The dependency directories whose own parent is not watched whole for this answer: a rename or replacement of any
/// other one is an event in its parent, which the answer rests on; these are checked by inode on every hit. A parent
/// watched only for named entries (the common dir, for its config and packed-refs) covers nothing below it.
fn anchors(deps: &[Dep]) -> Vec<PathBuf> {
    let whole: std::collections::HashSet<&Path> = deps
        .iter()
        .filter_map(|d| match d {
            Dep::Dir(p) => Some(p.as_path()),
            Dep::Entry(..) | Dep::ConfigNonBranchRemote(..) => None,
        })
        .collect();
    let mut out: Vec<PathBuf> = deps
        .iter()
        .map(Dep::dir)
        .filter(|d| d.parent().is_none_or(|p| !whole.contains(p)))
        .map(Path::to_path_buf)
        .collect();
    out.sort();
    out.dedup();
    out
}

/// SHA-256 of `<common>/config` entries outside `[branch ...]` and `[remote ...]`.
/// Returns `None` (fail-closed) when `cap == 0`, the file cannot be read or exceeds `cap`, fails config parsing,
/// or declares `include.*`/`includeIf.*`.
fn config_non_branch_remote_digest(common: &Path, cap: usize) -> Option<[u8; 32]> {
    if cap == 0 {
        return None;
    }
    let path = common.join("config");
    let (bytes, truncated) = match fleetd_infra::fs::read_no_follow(&path, cap as u64, false) {
        Ok(pair) => pair,
        Err(_) => return None,
    };
    if truncated {
        return None;
    }
    let body = String::from_utf8(bytes).ok()?;
    let entries = crate::gitfiles::parse_config(&body)?;
    let mut h = fleetd_infra::crypto::Sha256Running::new();
    for (key, value) in &entries {
        if key.starts_with("include.") || key.starts_with("includeif.") {
            return None;
        }
        if key.starts_with("branch.") || key.starts_with("remote.") {
            continue;
        }
        h.update(key.as_bytes());
        h.update(b"=");
        match value {
            Some(v) => {
                h.update(b"1:");
                h.update(v.as_bytes());
            }
            None => h.update(b"0"),
        }
        h.update(b"\0");
    }
    let hex = h.hexdigest();
    let raw = fleetd_infra::crypto::hex_decode_lower(&hex)?;
    <[u8; 32]>::try_from(raw.as_slice()).ok()
}

/// The directories and metadata entries a repository read rests on: the common dir's metadata entries (HEAD, config,
/// packed-refs, commondir, shallow, grafts — never its index/FETCH_HEAD), info/, worktrees/ and each room's metadata
/// entries (gitdir, HEAD, locked, commondir, config.worktree — never its index/COMMIT_EDITMSG), and every directory
/// under refs/ and logs/. None when the directory count passes `limit`.
pub fn repo_deps(common: &Path, limit: usize) -> Option<Vec<Dep>> {
    // Watch the names even when the directories don't exist yet. Adding the first detached
    // worktree creates worktrees/ without changing a ref, the common HEAD or its reflog.
    let mut out: Vec<_> = [
        "HEAD", "config", "config.worktree", "packed-refs", "commondir", "shallow", "grafts",
        "info", "worktrees", "refs", "logs",
    ].into_iter().map(|name| Dep::Entry(common.to_path_buf(), name.into())).collect();
    for sub in ["info", "worktrees"] {
        let dir = common.join(sub);
        if std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
            out.push(Dep::Dir(dir));
        }
    }
    if let Ok(rooms) = std::fs::read_dir(common.join("worktrees")) {
        for room in rooms.flatten() {
            if room.file_type().is_ok_and(|t| t.is_dir()) {
                let wt = room.path();
                for name in ["gitdir", "HEAD", "locked", "commondir", "config.worktree"] {
                    out.push(Dep::Entry(wt.clone(), name.into()));
                }
            }
        }
    }
    let mut unique_dirs: usize = out.iter().map(Dep::dir).collect::<std::collections::HashSet<_>>().len();
    if unique_dirs > limit {
        return None;
    }
    for sub in ["refs", "logs"] {
        let mut sub_out = Vec::new();
        tree(&common.join(sub), &mut sub_out, limit - unique_dirs)?;
        unique_dirs += sub_out.len();
        out.extend(sub_out);
    }
    Some(out)
}

/// Dependencies for pure commit-SHA immutable graph/diff queries (objects never mutate; only shallow/grafts/replace
/// or non-branch/remote config can alter them, bounded by `work.git_kept_s`).
pub fn object_deps(common: &Path) -> Vec<Dep> {
    let mut out = vec![
        Dep::Entry(common.to_path_buf(), "shallow".into()),
        Dep::ConfigNonBranchRemote(common.to_path_buf()),
    ];
    let info = common.join("info");
    if std::fs::symlink_metadata(&info).is_ok_and(|m| m.is_dir()) {
        out.push(Dep::Entry(info, "grafts".into()));
    }
    let replace = common.join("refs/replace");
    if std::fs::symlink_metadata(&replace).is_ok_and(|m| m.is_dir()) {
        out.push(Dep::Dir(replace));
    } else {
        let refs = common.join("refs");
        if std::fs::symlink_metadata(&refs).is_ok_and(|m| m.is_dir()) {
            out.push(Dep::Entry(refs, "replace".into()));
        }
    }
    out
}

/// Dependencies for config/remote reads (`config --local`, `remote`).
pub fn config_deps(common: &Path, gitdir: Option<&Path>) -> Vec<Dep> {
    let mut out = vec![Dep::Entry(common.to_path_buf(), "config".into())];
    match gitdir {
        Some(g) if g != common && std::fs::symlink_metadata(g).is_ok_and(|m| m.is_dir()) => {
            out.push(Dep::Entry(g.to_path_buf(), "config.worktree".into()));
        }
        _ => out.push(Dep::Entry(common.to_path_buf(), "config.worktree".into())),
    }
    out
}

/// Dependencies for ref-resolution reads (`for-each-ref`, `rev-parse refs/...`, `show-ref`, `symbolic-ref`).
pub fn refs_deps(common: &Path, limit: usize) -> Option<Vec<Dep>> {
    let mut out = vec![
        Dep::Entry(common.to_path_buf(), "HEAD".into()),
        Dep::Entry(common.to_path_buf(), "packed-refs".into()),
    ];
    tree(&common.join("refs"), &mut out, limit)?;
    let unique_dirs = out.iter().map(Dep::dir).collect::<std::collections::HashSet<_>>().len();
    (unique_dirs <= limit).then_some(out)
}

/// Dependencies for `reflog show <branch>`: watches only that branch's reflog entry under `<common>/logs/` (or the
/// nearest existing ancestor directory under `<common>/logs/`). Returns empty when `branch` is not safely confined.
pub fn reflog_deps(common: &Path, branch: &str) -> Vec<Dep> {
    let rel_str = if branch.starts_with("refs/") {
        branch.to_owned()
    } else {
        format!("refs/heads/{branch}")
    };
    let rel = Path::new(&rel_str);
    let confined = !branch.is_empty()
        && !branch.starts_with('/')
        && !branch.contains(['\\', '\0'])
        && rel.components().all(|c| matches!(c, std::path::Component::Normal(_)));
    if !confined {
        return Vec::new();
    }
    let logs = common.join("logs");
    let target = logs.join(rel);
    if let (Some(dir), Some(entry)) = (target.parent(), target.file_name()) {
        if std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
            return vec![Dep::Entry(dir.to_path_buf(), entry.to_os_string())];
        }
        if let Some(near) = dir
            .ancestors()
            .find(|a| a.starts_with(&logs) && std::fs::symlink_metadata(a).is_ok_and(|m| m.is_dir()))
        {
            return vec![Dep::Dir(near.to_path_buf())];
        }
    }
    vec![Dep::Entry(common.to_path_buf(), "logs".into())]
}

/// The dependencies of one room's status: its own tree and what its HEAD rests on (`head_deps`). Narrowed to config
/// sections outside `[branch ...]` and `[remote ...]` (`Dep::ConfigNonBranchRemote`), so a lane claim/release re-runs
/// no room status while any core/status/include config edit invalidates fail-closed. None for a room with submodules.
pub fn room_deps(common: &Path, gitdir: &Path, room: &Path, limit: usize) -> Option<Vec<Dep>> {
    if room.join(".gitmodules").exists() {
        return None;
    }
    let mut out = head_deps(common, gitdir);
    tree(room, &mut out, limit)?;
    (out.len() <= limit).then_some(out)
}

/// What a read of a room's commit (not its files) rests on: its gitdir, the non-branch/non-remote common config,
/// `info/`, the loose ref its HEAD names, and `packed-refs` only when that loose ref is absent (git always resolves a
/// regular loose ref before `packed-refs`, and deleting/packing the loose ref fires an event on its entry).
pub fn head_deps(common: &Path, gitdir: &Path) -> Vec<Dep> {
    let mut out = vec![
        Dep::Dir(gitdir.to_path_buf()),
        Dep::ConfigNonBranchRemote(common.to_path_buf()),
    ];
    if std::fs::symlink_metadata(common.join("info")).is_ok_and(|m| m.is_dir()) {
        out.push(Dep::Dir(common.join("info")));
    }
    let ref_name = fleetd_infra::fs::read_no_follow(&gitdir.join("HEAD"), 4096, false)
        .ok()
        .and_then(|(bytes, _)| String::from_utf8(bytes).ok())
        .and_then(|head| head.trim().strip_prefix("ref: ").map(str::to_owned));
    let mut loose_ref_present = false;
    if let Some(name) = ref_name {
        let rel = Path::new(&name);
        let confined = !name.is_empty()
            && !name.starts_with('/')
            && !name.contains(['\\', '\0'])
            && rel
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)));
        if confined {
            let path = common.join(rel);
            if let (Some(dir), Some(entry)) = (path.parent(), path.file_name()) {
                if std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
                    if std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
                        loose_ref_present = true;
                    }
                    out.push(Dep::Entry(dir.to_path_buf(), entry.to_os_string()));
                } else if let Some(near) = dir.ancestors().find(|a| {
                    a.starts_with(common)
                        && std::fs::symlink_metadata(a).is_ok_and(|m| m.is_dir())
                }) {
                    // A packed ref whose loose directory is gone: its first loose write makes that directory in the
                    // nearest one that exists, which is watched whole until then.
                    out.push(Dep::Dir(near.to_path_buf()));
                }
            }
        }
    }
    if !loose_ref_present {
        out.push(Dep::Entry(common.to_path_buf(), "packed-refs".into()));
    }
    out
}

/// Every directory under `top` (itself included), never through a link and never into a nested `.git`.
fn tree(top: &Path, out: &mut Vec<Dep>, limit: usize) -> Option<()> {
    if !std::fs::symlink_metadata(top).is_ok_and(|m| m.is_dir()) {
        return Some(());
    }
    let mut stack = vec![top.to_path_buf()];
    while let Some(dir) = stack.pop() {
        out.push(Dep::Dir(dir.clone()));
        if out.len() > limit {
            return None;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            if entry.file_name() == ".git" {
                continue;
            }
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(entry.path());
            }
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    //! The kept answers' invalidation, against real git and the kernel's events: each case is one way an answer could outlive what it read.
    use super::*;
    use std::process::Command;

    fn sh(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kept-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(dir).unwrap()
    }

    fn kept() -> Kept {
        Kept::new(Bounds { watch_max: 10_000, kept_for: Duration::from_secs(900), kept_bytes: 1 << 20, buffer: 64 << 10, file_bytes: 64 << 20 })
    }

    fn repo(at: &Path) {
        std::fs::create_dir_all(at).unwrap();
        sh(at, &["init", "-q", "-b", "main"]);
        std::fs::create_dir_all(at.join("a")).unwrap();
        std::fs::write(at.join("a/f.txt"), "one\n").unwrap();
        sh(at, &["add", "a/f.txt"]);
        sh(at, &["commit", "-qm", "one"]);
    }

    #[test]
    fn warm_read_sees_first_detached_worktree() {
        let t = scratch("first-detached");
        let root = t.join("repo");
        repo(&root);
        let room = t.join("room");
        let common = root.join(".git");
        let mut kept = kept();
        let git = Git { timeout: Duration::from_secs(30) };
        let args = ["worktree", "list", "--porcelain", "-z"];
        let mut list = || kept.run(&git, &root, &args, || repo_deps(&common, 100).unwrap(), RAW).out;
        assert_eq!(list().matches("worktree ").count(), 1);
        sh(&root, &["worktree", "add", "-q", "--detach", room.to_str().unwrap()]);
        assert_eq!(list(), git.call(&root, &args, RAW).out);
        let _ = std::fs::remove_dir_all(&t);
    }

    const STATUS: [&str; 4] = ["status", "--porcelain=v2", "-z", "--untracked-files=all"];
    const RAW: How = How { stdin: None, raw: true, read: true, unset: &[], env: &[] };

    fn status(kept: &mut Kept, room: &Path) -> String {
        let git = Git { timeout: Duration::from_secs(30) };
        let (gitdir, common) = crate::vcs::common_of(room).expect("a checkout");
        kept.run(&git, room, &STATUS, || room_deps(&common, &gitdir, room, 10_000).unwrap_or_default(), RAW).out
    }

    fn kept_with(watch_max: usize, kept_bytes: usize) -> Kept {
        Kept::new(Bounds { watch_max, kept_for: Duration::from_secs(900), kept_bytes, buffer: 64 << 10, file_bytes: 64 << 20 })
    }

    /// A checkout of `repo` with `extra` more directories in its tree, and an untracked file when `dirty`.
    fn room(at: &Path, extra: usize, dirty: bool) {
        repo(at);
        for i in 0..extra {
            std::fs::create_dir_all(at.join(format!("d{i}"))).unwrap();
        }
        if dirty {
            std::fs::write(at.join("u.txt"), "u\n").unwrap();
        }
    }

    /// The git processes one more status of `room` starts: 0 when its answer was kept.
    fn rerun(kept: &mut Kept, room: &Path) -> u64 {
        let before = kept.started;
        status(kept, room);
        kept.started - before
    }

    #[test]
    fn a_read_without_a_waiter_stays_live_without_walking_dependencies() {
        let r = scratch("no-waiter");
        repo(&r);
        let mut kept = kept();
        kept.waiter = None;
        let git = Git { timeout: Duration::from_secs(30) };
        let read = |kept: &mut Kept| {
            kept.run(&git, &r, &STATUS, || panic!("no watch can be installed"), RAW)
        };
        let before = read(&mut kept);
        assert!(before.ok() && before.out.is_empty());
        std::fs::write(r.join("new.txt"), "new\n").unwrap();
        let after = read(&mut kept);
        assert!(after.ok() && after.out.contains("new.txt"));
        assert_eq!(kept.started, 2);
        assert!(kept.held.is_empty());
    }

    #[test]
    fn a_read_refused_part_way_gives_back_its_watches_so_a_smaller_read_still_keeps() {
        let t = scratch("partway");
        let (big, small) = (t.join("big"), t.join("small"));
        room(&big, 20, false);
        room(&small, 0, false);
        let mut kept = kept_with(12, 1 << 20);
        status(&mut kept, &big);
        status(&mut kept, &small);
        assert_eq!(rerun(&mut kept, &small), 0, "the small room's answer is kept beside a room that did not fit");
        assert!(rerun(&mut kept, &big) > 0, "the room past the budget reads live");
    }

    #[test]
    fn a_read_past_the_budget_is_not_walked_again_until_the_kept_bound() {
        // Each board walked every directory of every room the budget refused, only to be refused again.
        let t = scratch("rewalk");
        let big = t.join("big");
        room(&big, 20, false);
        let mut kept = kept_with(12, 1 << 20);
        let git = Git { timeout: Duration::from_secs(30) };
        let (gitdir, common) = crate::vcs::common_of(&big).expect("a checkout");
        let walks = std::cell::Cell::new(0);
        for _ in 0..3 {
            kept.run(&git, &big, &STATUS, || {
                walks.set(walks.get() + 1);
                room_deps(&common, &gitdir, &big, 10_000).unwrap_or_default()
            }, RAW);
        }
        assert_eq!(walks.get(), 1, "a refused read's tree is walked once per work.git_kept_s, not once per read");
    }

    #[test]
    fn an_ignored_watch_frees_a_slot_before_its_answer_is_dropped() {
        let t = scratch("ignored-slot");
        let (a, b) = (t.join("a"), t.join("b"));
        repo(&a);
        repo(&b);
        let git = Git { timeout: Duration::from_secs(30) };
        let mut kept = kept_with(1, 1 << 20);
        let read = |kept: &mut Kept, room: &Path| {
            let ran = kept.run(&git, room, &STATUS, || vec![Dep::Dir(room.join("a"))], RAW);
            assert!(ran.ok(), "git status failed: {}", ran.err);
            ran.out
        };
        assert!(read(&mut kept, &a).is_empty());
        assert!(read(&mut kept, &b).is_empty(), "the second read is live while the slot is full");
        assert_eq!(kept.held.len(), 1);
        assert_eq!(kept.refused.len(), 1);
        std::fs::remove_dir_all(a.join("a")).unwrap();
        // The kernel queues IN_IGNORED when the removed directory's last reference goes, not at the rmdir: anything that
        // has it open then (a parallel walker of the temp dir) holds the event back. Drain until it comes, within a bound.
        let deadline = Instant::now() + Duration::from_secs(10);
        kept.drain();
        while kept.waiter.as_ref().unwrap().watching(&a.join("a")) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            kept.drain();
        }
        assert!(!kept.waiter.as_ref().unwrap().watching(&a.join("a")), "the kernel ended the directory watch");
        assert_eq!(kept.held.len(), 1, "the old answer was not looked up or expired");

        // The kernel queues a write's IN_CLOSE_WRITE when the file's last reference goes, which on a loaded node can be
        // after the write returned: a watch armed in between is handed the finished write's own close event, the new
        // answer is refused as changed, and the next read runs git again. Wait for the test's write to settle before
        // the store reads, so the seat counts what it refuses as a stale answer would be measured on.
        let mut settled = Waiter::new(4096).unwrap();
        settled.watch_dir(&b.join("a")).unwrap();
        std::fs::write(b.join("a/b.txt"), "b\n").unwrap();
        let bound = Instant::now() + Duration::from_secs(10);
        loop {
            let left = bound.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "the kernel never reported the test's own write closed");
            let signals = settled.wait(Some(left)).unwrap();
            if signals.iter().any(|s| matches!(s, Signal::Dir { name: Some(name), settled: true, .. } if name == "b.txt")) {
                break;
            }
        }
        drop(settled);
        assert!(read(&mut kept, &b).contains("a/b.txt"));
        let started = kept.started;
        assert!(read(&mut kept, &b).contains("a/b.txt"));
        assert_eq!(kept.started, started, "the new room should be kept even with the old answer still held");
        assert_eq!(kept.held.len(), 2);

        std::fs::create_dir(a.join("a")).unwrap();
        std::fs::write(a.join("a/new.txt"), "new\n").unwrap();
        assert!(read(&mut kept, &a).contains("a/new.txt"));
        assert!(!kept.waiter.as_ref().unwrap().watching(&a.join("a")), "rearming cannot take a slot that B still owns");
        assert!(kept.waiter.as_ref().unwrap().watching(&b.join("a")));
    }

    #[test]
    fn a_capacity_refused_room_is_kept_when_a_slot_opens() {
        let t = scratch("capacity-retry");
        let (r, blocker) = (t.join("room"), t.join("blocker"));
        room(&r, 3, true);
        std::fs::create_dir(&blocker).unwrap();
        let git = Git { timeout: Duration::from_secs(30) };
        let (gitdir, common) = crate::vcs::common_of(&r).unwrap();
        let deps = room_deps(&common, &gitdir, &r, 10_000).unwrap();
        let watch_max = deps.len();
        let unique = deps.iter().map(Dep::dir).collect::<std::collections::HashSet<_>>().len();
        let blocked: Vec<Dep> = (0..(watch_max - unique + 1)).map(|i| {
            let dir = blocker.join(i.to_string());
            std::fs::create_dir(&dir).unwrap();
            Dep::Dir(dir)
        }).collect();
        let mut kept = kept_with(watch_max, 1 << 20);
        assert!(kept.run(&git, &r, &["rev-parse", "--show-toplevel"], || blocked, RAW).ok());
        assert_eq!(kept.held.len(), 1);

        let walks = std::cell::Cell::new(0);
        let read = |kept: &mut Kept| {
            let ran = kept.run(&git, &r, &STATUS, || {
                walks.set(walks.get() + 1);
                room_deps(&common, &gitdir, &r, watch_max).expect("the room fits by itself")
            }, RAW);
            assert!(ran.ok(), "git status failed: {}", ran.err);
            ran.out
        };
        let started = kept.started;
        assert!(read(&mut kept).contains("u.txt"));
        std::fs::write(r.join("while-blocked.txt"), "new\n").unwrap();
        for _ in 0..2 {
            assert!(read(&mut kept).contains("while-blocked.txt"));
        }
        assert_eq!(kept.started - started, 3, "the refused room is still read live");
        assert_eq!(walks.get(), 1, "rolling back partial claims must not trigger a second walk");

        // Only the blocking answer expires; the refusal was recorded just now and is far inside its TTL.
        let held = kept.held.values_mut().next().unwrap();
        held.at = Instant::now() - kept.bounds.kept_for;
        assert!(read(&mut kept).contains("u.txt"));
        assert_eq!(walks.get(), 2, "the room should retry as soon as the slot is free");
        let started = kept.started;
        assert!(read(&mut kept).contains("u.txt"));
        assert_eq!(kept.started, started, "the successful retry becomes a cache hit");
        std::fs::write(r.join("d0/new.txt"), "new\n").unwrap();
        assert!(read(&mut kept).contains("d0/new.txt"), "the retried answer still invalidates on a real write");
        assert_eq!(walks.get(), 3);
    }

    #[test]
    fn a_room_with_submodules_stays_live_when_watch_capacity_opens() {
        let t = scratch("noncapacity-refusal");
        let r = t.join("room");
        room(&r, 0, true);
        std::fs::write(r.join(".gitmodules"), "").unwrap();
        let git = Git { timeout: Duration::from_secs(30) };
        let (gitdir, common) = crate::vcs::common_of(&r).unwrap();
        let mut kept = kept_with(1, 1 << 20);
        assert!(kept.run(&git, &r, &["rev-parse", "--show-toplevel"], || vec![Dep::Dir(t)], RAW).ok());
        assert_eq!(kept.held.len(), 1);
        let walks = std::cell::Cell::new(0);
        let read = |kept: &mut Kept| {
            let ran = kept.run(&git, &r, &STATUS, || {
                walks.set(walks.get() + 1);
                room_deps(&common, &gitdir, &r, 10_000).unwrap_or_default()
            }, RAW);
            assert!(ran.ok(), "git status failed: {}", ran.err);
            ran.out
        };
        assert!(read(&mut kept).contains("u.txt"));
        let held = kept.held.values_mut().next().unwrap();
        held.at = Instant::now() - kept.bounds.kept_for;
        std::fs::write(r.join("new.txt"), "new\n").unwrap();
        assert!(read(&mut kept).contains("new.txt"));
        assert!(kept.held.is_empty(), "the submodule refusal remains live when the blocking watch goes");
        assert_eq!(walks.get(), 1, "a deliberate refusal is not walked again when capacity opens");
    }

    #[test]
    fn an_evicted_answer_gives_back_its_watches() {
        // Room for two rooms' watches and one answer's bytes: the answer evicted for C's must free its watches for it.
        let t = scratch("evicted");
        let rooms: Vec<PathBuf> = ["a", "b", "c"].iter().map(|n| t.join(n)).collect();
        for r in &rooms {
            room(r, 0, true);
        }
        let mut kept = kept_with(10, 15);
        for r in &rooms {
            assert!(status(&mut kept, r).contains("u.txt"));
        }
        assert_eq!(rerun(&mut kept, &rooms[2]), 0, "the last room's answer is kept: the evicted ones let go of their watches");
    }

    #[test]
    fn a_replaced_answer_gives_back_its_bytes() {
        // A re-read answer replaced its old one without subtracting the old one's bytes: over a day the count passed
        // work.git_kept_bytes and every new answer was evicted the moment it was kept. Force the same invalidation the
        // kernel eventually reports rather than writing the file each time: this tooth measures replacement accounting,
        // and a write's close event can reach the inotify queue after the next read has cached its answer (land gate
        // job_00af3910f071b3511fdcc18d), making the timing rather than the accounting the thing under test.
        let t = scratch("bytes");
        let r = t.join("r");
        room(&r, 0, true);
        let mut kept = kept_with(10_000, 100);
        for _ in 0..30 {
            *kept.dirs.entry(r.clone()).or_default() += 1;
            assert!(status(&mut kept, &r).contains("u.txt"));
        }
        assert_eq!(rerun(&mut kept, &r), 0, "a small answer re-read thirty times is still kept");
    }

    #[test]
    fn a_first_loose_ref_under_a_missing_directory_moves_the_status_that_rests_on_it() {
        let t = scratch("loose");
        let root = t.join("repo");
        repo(&root);
        let first = sh(&root, &["rev-parse", "HEAD"]);
        std::fs::write(root.join("a/f.txt"), "two\n").unwrap();
        sh(&root, &["commit", "-qam", "two"]);
        let second = sh(&root, &["rev-parse", "HEAD"]);
        let room = t.join("room");
        sh(&root, &["worktree", "add", "-q", "-b", "lane/x", room.to_str().unwrap(), &first]);
        sh(&root, &["pack-refs", "--all"]);
        let lane_dir = root.join(".git/refs/heads/lane");
        let _ = std::fs::remove_dir(&lane_dir);
        assert!(!lane_dir.exists(), "the lane's ref is packed and its directory gone");
        let mut kept = kept();
        assert_eq!(status(&mut kept, &room), "", "the room starts clean");
        // The ref moves from the shared checkout: a first loose ref, in a directory that did not exist.
        sh(&root, &["update-ref", "refs/heads/lane/x", &second]);
        assert!(!status(&mut kept, &room).is_empty(), "the room's HEAD moved, so its status is no longer the kept clean one");
    }

    #[test]
    fn a_directory_renamed_and_made_again_is_watched_at_its_new_inode() {
        let t = scratch("renamed");
        let room = t.join("repo");
        repo(&room);
        let mut kept = kept();
        assert_eq!(status(&mut kept, &room), "");
        std::fs::rename(room.join("a"), room.join("b")).unwrap();
        std::fs::create_dir(room.join("a")).unwrap();
        let moved = status(&mut kept, &room);
        assert!(moved.contains("b/f.txt"), "the rename is seen: {moved:?}");
        // A write in the new a/: only a watch on the new inode sees it.
        std::fs::write(room.join("a/new.txt"), "new\n").unwrap();
        let after = status(&mut kept, &room);
        assert!(after.contains("a/new.txt"), "a file in the made-again directory is on the next status: {after:?}");
    }

    #[test]
    fn an_answer_whose_checkout_was_moved_away_and_replaced_is_not_served() {
        let t = scratch("replaced");
        let room = t.join("x/repo");
        repo(&room);
        let mut kept = kept();
        assert_eq!(status(&mut kept, &room), "");
        // Everything the answer watched moves with its parent; a different checkout now stands at the same path.
        std::fs::rename(t.join("x"), t.join("y")).unwrap();
        repo(&room);
        std::fs::write(room.join("untracked.txt"), "u\n").unwrap();
        let now = status(&mut kept, &room);
        assert!(now.contains("untracked.txt"), "the checkout now at the path is the one read: {now:?}");
    }

    #[test]
    fn a_replaced_refs_tree_is_read_at_its_new_inode() {
        let t = scratch("refs");
        let root = t.join("repo");
        repo(&root);
        let first = sh(&root, &["rev-parse", "HEAD"]);
        std::fs::write(root.join("a/f.txt"), "two\n").unwrap();
        sh(&root, &["commit", "-qam", "two"]);
        let second = sh(&root, &["rev-parse", "HEAD"]);
        let room = t.join("room");
        sh(&root, &["worktree", "add", "-q", "-b", "lane/x", room.to_str().unwrap(), &first]);
        let mut kept = kept();
        assert_eq!(status(&mut kept, &room), "", "the room starts clean");
        // The refs tree is replaced whole: the lane's loose ref now names another commit, and no directory the answer
        // watched by entry saw an event for that name.
        let refs = root.join(".git/refs");
        std::fs::rename(&refs, root.join(".git/refs.old")).unwrap();
        std::fs::create_dir_all(refs.join("heads/lane")).unwrap();
        std::fs::create_dir_all(refs.join("tags")).unwrap();
        std::fs::write(refs.join("heads/main"), format!("{second}\n")).unwrap();
        std::fs::write(refs.join("heads/lane/x"), format!("{second}\n")).unwrap();
        assert!(!status(&mut kept, &room).is_empty(), "the room's HEAD moved with the new refs tree");
    }

    #[test]
    fn branch_and_remote_config_writes_do_not_invalidate_room_status_but_core_changes_do() {
        let t = scratch("cfg-narrow");
        let root = t.join("repo");
        repo(&root);
        let room = t.join("room");
        sh(&root, &["worktree", "add", "-q", "-b", "lane/x", room.to_str().unwrap()]);
        let mut kept = kept();
        assert_eq!(status(&mut kept, &room), "");
        assert_eq!(rerun(&mut kept, &room), 0, "warm room status hits cache");

        // Writing a branch lease or remote entry to .git/config must NOT invalidate room status.
        sh(&root, &["config", "--local", "branch.lane/other.fabLeaseHolder", "seat-a"]);
        sh(&root, &["config", "--local", "remote.extra.url", "https://example.invalid/x.git"]);
        assert_eq!(
            rerun(&mut kept, &room),
            0,
            "branch/remote config writes must not re-run room git status"
        );

        // Changing a non-branch/non-remote config key (e.g. core.*) MUST invalidate room status fail-closed.
        sh(&root, &["config", "--local", "core.autocrlf", "input"]);
        assert_eq!(
            rerun(&mut kept, &room),
            1,
            "core.* config change must invalidate cached room status"
        );
        let _ = std::fs::remove_dir_all(&t);
    }

    #[test]
    fn packed_refs_write_does_not_invalidate_room_status_with_loose_head_ref() {
        let t = scratch("packed-loose");
        let root = t.join("repo");
        repo(&root);
        let room = t.join("room");
        sh(&root, &["worktree", "add", "-q", "-b", "lane/loose", room.to_str().unwrap()]);
        assert!(root.join(".git/refs/heads/lane/loose").is_file(), "lane/loose must be a loose ref");

        let mut kept = kept();
        assert_eq!(status(&mut kept, &room), "");
        assert_eq!(rerun(&mut kept, &room), 0);

        let sha = sh(&root, &["rev-parse", "HEAD"]);
        std::fs::write(
            root.join(".git/packed-refs"),
            format!("# pack-refs with: peeled fully-peeled sorted \n{sha} refs/heads/unrelated\n"),
        )
        .unwrap();
        assert_eq!(
            rerun(&mut kept, &room),
            0,
            "packed-refs write must not invalidate room status whose HEAD resolves to a loose ref"
        );

        // Packing refs (deleting the loose ref) MUST invalidate so subsequent updates are observed.
        sh(&root, &["pack-refs", "--all"]);
        assert!(!root.join(".git/refs/heads/lane/loose").exists());
        assert_eq!(
            rerun(&mut kept, &room),
            1,
            "deleting/packing the loose ref must invalidate room status"
        );
        let _ = std::fs::remove_dir_all(&t);
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use std::process::Command;
    use std::sync::mpsc;

    #[test]
    fn head_deps_rejects_traversal_ref_and_fifo_head() {
        let dir = std::env::temp_dir().join(format!("g5-kept-w3-head-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let common = dir.join("common");
        let gitdir = dir.join("gitdir");
        let outside = dir.join("outside");
        for d in [&common, &gitdir, &outside] {
            std::fs::create_dir_all(d).unwrap();
        }

        let common_real = std::fs::canonicalize(&common).unwrap();
        let gitdir_real = std::fs::canonicalize(&gitdir).unwrap();
        let confined = |d: &Dep| {
            !d.dir()
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
                && std::fs::canonicalize(d.dir())
                    .ok()
                    .is_some_and(|r| r.starts_with(&common_real) || r.starts_with(&gitdir_real))
        };

        std::fs::write(gitdir.join("HEAD"), "ref: ../outside/branch\n").unwrap();
        let rel_deps = head_deps(&common, &gitdir);
        assert!(
            rel_deps.iter().all(confined),
            "relative HEAD ref traversal escaped common: {rel_deps:?}"
        );

        std::fs::write(gitdir.join("HEAD"), format!("ref: {}/branch\n", outside.display())).unwrap();
        let abs_deps = head_deps(&common, &gitdir);
        assert!(
            abs_deps.iter().all(confined),
            "absolute HEAD ref escaped common: {abs_deps:?}"
        );

        let head = gitdir.join("HEAD");
        std::fs::remove_file(&head).unwrap();
        let status = Command::new("mkfifo").arg(&head).status().unwrap();
        assert!(status.success(), "mkfifo failed");

        let (tx, rx) = mpsc::channel();
        let (c_clone, g_clone) = (common.clone(), gitdir.clone());
        let handle = std::thread::spawn(move || {
            let _ = head_deps(&c_clone, &g_clone);
            let _ = tx.send(());
        });
        let got = rx.recv_timeout(Duration::from_millis(300));
        if got.is_err() {
            let _ = std::fs::OpenOptions::new().write(true).open(&head);
        }
        let _ = handle.join();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(got.is_ok(), "head_deps must refuse a FIFO HEAD without blocking");
    }
}
