
use crate::git::{Git, How, Ran};
use fleetd_infra::wait::{Signal, Waiter};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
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
    /// The kernel's inotify queue bound (fleetd_bones::settings::INOTIFY_BUFFER_BYTES): one read of the queue.
    pub buffer: usize,
    /// `work.git_file_bytes`: the most of one repository file read in process (crate::gitfiles); 0 asks git every time.
    pub file_bytes: usize,
}

type Key = (PathBuf, Vec<String>, Option<Vec<u8>>);

/// Which part of a claimed directory an answer rests on.
#[derive(Clone, Debug, PartialEq)]
enum Part {
    Whole,
    Name(Arc<OsStr>),
    ConfigCore,
}

/// One dependency of a kept answer, and the generations it was read at. A room's status rests on some 1,500 of
/// these, so the directory's name is the claim's own, never a copy: with five copies a folder these held 250 MB of
/// the front. Sorted by directory within one answer.
#[derive(Clone, Debug)]
struct Rest {
    dir: Arc<Path>,
    part: Part,
    own: u64,
    me: u64,
}

/// The directories `rests` rest on, each once.
fn folders(rests: &[Rest]) -> impl Iterator<Item = &Arc<Path>> {
    rests.chunk_by(|a, b| a.dir == b.dir).map(|same| &same[0].dir)
}

struct Held {
    ran: Ran,
    /// What it rests on. Each of the directories is claimed (`Kept::claims`), and given back when it goes.
    rests: Vec<Rest>,
    /// The answer's top directories (none under another it rests on) and the inode each was watched at: a rename above
    /// them makes no event here, so a hit checks them.
    anchors: Vec<(Arc<Path>, (u64, u64))>,
    epoch: u64,
    at: Instant,
    size: usize,
}

/// The last armed inode at a path, and how many answers (including the read in flight) claim the path. The generations
/// live and go with the claim: an event nobody rests on is not counted.
struct Claim {
    id: (u64, u64),
    users: usize,
    /// Any event in it.
    any: u64,
    /// It went, or moved.
    me: u64,
    /// An event naming one of these entries, for the entries an answer named.
    names: Vec<(Arc<OsStr>, u64)>,
}

impl Claim {
    fn name(&self, name: &OsStr) -> u64 {
        self.names.iter().find(|(n, _)| **n == *name).map_or(0, |(_, moved)| *moved)
    }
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

/// A file's identity as one stat says it: (dev, ino, size, mtime ns, ctime ns), None when it is not there.
type Stamp = Option<(u64, u64, u64, i128, i128)>;

/// own-stamp: fold: the kept record keys a file by the identity it read
fn stamp(path: &Path) -> Stamp {
    const NS: i128 = 1_000_000_000;
    let m = std::fs::symlink_metadata(path).ok()?;
    let ns = |s: i64, n: i64| i128::from(s) * NS + i128::from(n);
    Some((m.dev(), m.ino(), m.size(), ns(m.mtime(), m.mtime_nsec()), ns(m.ctime(), m.ctime_nsec())))
}

/// A directory's target `(dev, ino)` (following links so a linked repository carries the identity of the repository
/// it points at now).
fn dir_id(path: &Path) -> Option<(u64, u64)> {
    std::fs::metadata(path).ok().filter(|m| m.is_dir()).map(|m| (m.dev(), m.ino()))
}

/// What can change git's answer about named objects: the repository's own directory identities (`common` and
/// `common/objects`, so another repository recreated or linked at the same path never inherits these answers),
/// the grafts, shallow, replace, alternates and attributes marks, and the config outside the branch and remote
/// sections (a lane claim writes those many times a minute).
#[derive(Clone, Debug, PartialEq)]
struct Ground {
    repo: [(u64, u64); 2],
    marks: [Stamp; 7],
    config: [u8; 32],
}

impl Ground {
    /// This ground in one word, for a process that cannot compare it field by field.
    fn name(&self) -> String {
        fleetd_infra::crypto::sha256_hex(format!("{self:?}").as_bytes())
    }
}

/// One repository's answers about named objects, and the facts read from them.
struct Fixed {
    /// The config file as last hashed: it is read again only when its stat moved.
    config_at: Stamp,
    ground: Ground,
    /// Moves with the ground, so an answer read across a change is never kept.
    generation: u64,
    held: HashMap<Key, Settled>,
}

struct Settled {
    ran: Ran,
    asked: Instant,
    size: usize,
}

/// What one settled answer costs beyond its text: its key's words, the map's row and the allocator's rounding.
const SETTLED_ROW: usize = 256;
/// A fixed answer longer than this is not written to disk: the trunk's message walk, one call that every land makes again.
const SAVED_ROW_MAX: usize = 64 << 10;
/// How many times `work.git_kept_s` a fixed answer nobody asks for stays, so an hour without a board costs none of them.
/// One longer than [`SAVED_ROW_MAX`] goes after one: each land of the trunk leaves some.
const UNASKED_TIMES: u32 = 96;
/// The longest a quiet room's status is believed ([`RoomMarks::believed`]).
const QUIET_MAX: Duration = Duration::from_secs(24 * 3600);

/// The fixed answers are written again once those new since the last write are one part in this many of all held, so the
/// bytes written follow the bytes learned, and a restart asks again for less than that part.
const SAVE_SHARE: usize = 16;
/// Nor does a restart ask again for this many room statuses: each is a few bytes that took git 0.2 CPU s. By bytes
/// alone 472 of them were never written, and each restart of the front paid 96 CPU s for them.
const SAVE_ROOMS: usize = 64;

/// The fixed answers on disk.
#[derive(Serialize, Deserialize)]
pub(crate) struct Saved {
    v: String,
    repos: Vec<SavedRepo>,
}

#[derive(Serialize, Deserialize)]
struct SavedRepo {
    common: PathBuf,
    ground: String,
    rows: Vec<SavedRow>,
}

/// (cwd, words, code, stdout, stderr)
type SavedRow = (PathBuf, Vec<String>, i32, String, String);

/// Which build's answers these are: a verdict kept as a fact is the judge's reading, so another judge starts cold. It is
/// taken from the judge's own text, so no one has a number to raise.
fn saved_version() -> String {
    let mut h = fleetd_infra::crypto::Sha256Running::new();
    for text in [include_str!("kept.rs"), include_str!("vcs.rs"), include_str!("trunkgain.rs")] {
        h.update(text.as_bytes());
    }
    h.hexdigest()
}

pub struct Kept {
    /// Answers about named objects, by common dir (see the module header).
    fixed: HashMap<PathBuf, Fixed>,
    fixed_bytes: usize,
    /// Bytes of fixed answers settled since the last `take_unsaved`.
    unsaved: usize,
    /// Room statuses among them ([`Kept::learn_room`]).
    unsaved_rooms: usize,
    generations: u64,
    swept: Instant,
    waiter: Option<Waiter>,
    bounds: Bounds,
    /// Bounded by `claims` (removed when `common` has 0 remaining claims and cleared on `forget()`).
    config_core: HashMap<PathBuf, ConfigCore>,
    /// Moves when events were lost.
    epoch: u64,
    /// A watched directory went or moved since the answers were last looked over for it.
    gone: bool,
    /// Answer references, not live occupancy: `IN_IGNORED` can end a watch before its last answer is dropped.
    claims: HashMap<Arc<Path>, Claim>,
    refused: HashMap<Key, Refusal>,
    held: HashMap<Key, Held>,
    order: VecDeque<Key>,
    bytes: usize,
    /// Every git process this resident started for the board, for its own accounting.
    pub started: u64,
}

/// State carried between `Kept::begin` and `Kept::finish` / `Kept::abort` so slow git or file I/O
/// runs without holding the board's shared resident mutex.
pub(crate) struct PendingRun {
    key: Key,
    /// What it rests on, claimed, at the generations before it was read.
    before: Option<Vec<Rest>>,
    epoch: u64,
    pub(crate) file_bytes: usize,
}

impl PendingRun {
    /// Whether the folder watches hold this read: `before` is the claimed rests, Some only when every dependency
    /// armed. A room the watch cannot hold (too big for `work.git_watch_max`, refused, no inotify) reads live
    /// every walk, its miss carrying None.
    pub(crate) fn watched(&self) -> bool {
        self.before.is_some()
    }
}

/// Outcome of `Kept::begin`: either a fresh kept answer or an armed miss ready to run lock-free.
pub(crate) enum Begin {
    Hit(Ran),
    Miss(PendingRun),
}

impl Kept {
    /// A kept-answer store; with no inotify at all every read runs live, as before.
    pub fn new(bounds: Bounds) -> Kept {
        Kept::on(Waiter::new(bounds.buffer).ok(), bounds)
    }

    /// A throwaway direct reader with no inotify fd: answers via `gitfiles` when possible and falls back to live git,
    /// without allocating watches or touching the board's shared resident.
    pub(crate) fn direct(file_bytes: usize) -> Kept {
        Kept::on(None, Bounds { watch_max: 0, kept_for: Duration::ZERO, kept_bytes: 0, buffer: 0, file_bytes })
    }

    fn on(waiter: Option<Waiter>, bounds: Bounds) -> Kept {
        Kept {
            fixed: HashMap::new(),
            fixed_bytes: 0,
            unsaved: 0,
            unsaved_rooms: 0,
            generations: 0,
            swept: Instant::now(),
            waiter,
            bounds,
            config_core: HashMap::new(),
            epoch: 0,
            gone: false,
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
        self.fit();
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
                    Signal::Dir { dir, name, .. } => {
                        let Some(claim) = self.claims.get_mut(dir.as_path()) else { continue };
                        claim.any += 1;
                        match name {
                            Some(name) => {
                                if let Some((_, moved)) = claim.names.iter_mut().find(|(n, _)| **n == *name) {
                                    *moved += 1;
                                }
                            }
                            None => {
                                claim.me += 1;
                                self.gone = true;
                            }
                        }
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
            let cur = self.claims.get(common.as_path()).map_or(0, |c| c.name(OsStr::new("config")));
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
            let cur = self.claims.get(common.as_path()).map_or(0, |c| c.name(OsStr::new("config")));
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

    /// The generations `rest` stands at now, None when its directory is no longer claimed.
    fn gens(&self, rest: &Rest) -> Option<(u64, u64)> {
        let claim = self.claims.get(&rest.dir)?;
        let own = match &rest.part {
            Part::Whole => claim.any,
            Part::Name(n) => claim.name(n),
            Part::ConfigCore => self.config_core.get(&*rest.dir).map_or(0, |c| c.core_gen),
        };
        Some((own, claim.me))
    }

    /// Watch every dependency's directory and claim it. A refused read gives back its partial claims.
    fn claim(&mut self, deps: &[Dep]) -> Result<Vec<Rest>, Refuse> {
        let mut sorted: Vec<&Dep> = deps.iter().collect();
        sorted.sort_by_key(|d| d.dir());
        let mut rests: Vec<Rest> = Vec::with_capacity(sorted.len());
        for same in sorted.chunk_by(|a, b| a.dir() == b.dir()) {
            let dir = match self.arm(same[0].dir()) {
                Ok(dir) => dir,
                Err(reason) => {
                    self.release(&rests);
                    return Err(reason);
                }
            };
            for dep in same {
                let part = match dep {
                    Dep::Dir(_) => Part::Whole,
                    Dep::Entry(_, name) => Part::Name(self.named(&dir, name)),
                    Dep::ConfigNonBranchRemote(_) => {
                        self.named(&dir, OsStr::new("config"));
                        Part::ConfigCore
                    }
                };
                rests.push(Rest { dir: dir.clone(), part, own: 0, me: 0 });
            }
        }
        Ok(rests)
    }

    /// Count the events naming `name` in the claimed `dir` from now on.
    fn named(&mut self, dir: &Path, name: &OsStr) -> Arc<OsStr> {
        let Some(claim) = self.claims.get_mut(dir) else { return Arc::from(name) };
        if let Some((held, _)) = claim.names.iter().find(|(n, _)| **n == *name) {
            return held.clone();
        }
        let held: Arc<OsStr> = Arc::from(name);
        claim.names.push((held.clone(), 0));
        held
    }

    /// Rest one more answer on `dir`, watched at the inode it names now.
    fn arm(&mut self, dir: &Path) -> Result<Arc<Path>, Refuse> {
        let waiter = self.waiter.as_mut().ok_or(Refuse::Unwatchable)?;
        let id = identity(dir).ok_or(Refuse::Gone)?;
        let held = self.claims.get_key_value(dir).map(|(held, _)| held.clone());
        if let Some(claim) = self.claims.get_mut(dir) {
            if claim.id == id && waiter.watching(dir) {
                claim.users += 1;
                return held.ok_or(Refuse::Gone);
            }
            // A different inode or a gap in coverage: old claims can still be released, but never served.
            waiter.unwatch_dir(dir);
            claim.me += 1;
        }
        if waiter.watch_count() >= self.bounds.watch_max {
            return Err(Refuse::Capacity);
        }
        let held = held.unwrap_or_else(|| Arc::from(dir));
        waiter.watch_shared(&held).map_err(|e| match e.kind() {
            std::io::ErrorKind::StorageFull => Refuse::Capacity,
            _ => Refuse::Unwatchable,
        })?;
        let claim = self.claims.entry(held.clone()).or_insert(Claim { id, users: 0, any: 0, me: 0, names: Vec::new() });
        claim.id = id;
        claim.users += 1;
        Ok(held)
    }

    /// One answer no longer rests on `rests`: a directory nothing rests on any more is unwatched.
    fn release(&mut self, rests: &[Rest]) {
        for dir in folders(rests) {
            let Some(claim) = self.claims.get_mut(dir) else { continue };
            claim.users -= 1;
            if claim.users == 0 {
                self.claims.remove(dir);
                self.config_core.remove(&**dir);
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
            self.release(&gone.rests);
        }
    }

    /// The answer to one question is no longer asked for here: it goes, and its watches with it.
    pub(crate) fn let_go(&mut self, cwd: &Path, args: &[&str], how: How) {
        let key = key(cwd, args, how);
        if self.held.contains_key(&key) {
            self.drop_held(&key);
            self.order.retain(|k| k != &key);
        }
    }

    /// Answers past `work.git_kept_s` go, oldest first (`order` is the order they were kept in), and so do refusals.
    /// An answer whose own directory went (a closed room's) can never be served again: it goes as soon as the kernel says so.
    fn expire(&mut self) {
        if std::mem::take(&mut self.gone) {
            let stands = |h: &Held| h.anchors.iter().all(|(dir, id)| identity(dir).as_ref() == Some(id));
            let ended: Vec<Key> = self.held.iter().filter(|(_, h)| !stands(h)).map(|(k, _)| k.clone()).collect();
            for key in &ended {
                self.drop_held(key);
            }
            if !ended.is_empty() {
                self.order.retain(|k| self.held.contains_key(k));
            }
        }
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

    fn prepare(&mut self, key: &Key, deps: impl FnOnce() -> Vec<Dep>) -> Option<Vec<Rest>> {
        let free = self.watch_space()?;
        if self.refused.get(key).is_some_and(|r| r.retry_above.is_none_or(|then| free <= then)) {
            return None;
        }
        let deps = deps();
        let retry_above = match if deps.is_empty() { Err(Refuse::Unwatchable) } else { self.claim(&deps) } {
            Ok(mut rests) => {
                self.refused.remove(key);
                self.prime_config_core(&deps);
                for rest in &mut rests {
                    (rest.own, rest.me) = self.gens(rest).unwrap_or_default();
                }
                return Some(rests);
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
            && held.rests.iter().all(|r| waiter.watching(&r.dir) && self.gens(r) == Some((r.own, r.me)))
    }

    /// The generation `common`'s fixed answers stand on now, None when nothing about it may be kept (no kept time or
    /// bytes, or a config this reader does not hold whole). A changed ground drops every answer that stood on it.
    fn ground(&mut self, common: &Path) -> Option<u64> {
        if self.bounds.kept_for.is_zero() || self.bounds.kept_bytes == 0 {
            self.drop_fixed(common);
            return None;
        }
        let (Some(common_id), Some(objects_id)) = (dir_id(common), dir_id(&common.join("objects"))) else {
            self.drop_fixed(common);
            return None;
        };
        let config_at = stamp(&common.join("config"));
        let marks = [
            stamp(&common.join("shallow")),
            stamp(&common.join("info/grafts")),
            stamp(&common.join("info/attributes")),
            stamp(&common.join("refs/replace")),
            stamp(&common.join("config.worktree")),
            stamp(&common.join("objects/info/alternates")),
            common.parent().and_then(|top| stamp(&top.join(".gitattributes"))),
        ];
        let config = match self.fixed.get(common) {
            Some(f) if f.config_at == config_at => Some(f.ground.config),
            _ => config_non_branch_remote_digest(common, self.bounds.file_bytes.max(MIN_CONFIG_BYTES)),
        };
        let Some(config) = config else {
            self.drop_fixed(common);
            return None;
        };
        let ground = Ground { repo: [common_id, objects_id], marks, config };
        if let Some(f) = self.fixed.get_mut(common) {
            if f.ground == ground {
                f.config_at = config_at;
                return Some(f.generation);
            }
        }
        self.drop_fixed(common);
        self.generations += 1;
        let generation = self.generations;
        self.fixed.insert(common.to_path_buf(), Fixed { config_at, ground, generation, held: HashMap::new() });
        Some(generation)
    }

    /// Current content-addressed ground name for `common` (same guard `run_fixed` uses), None when uncached/unreadable.
    pub(crate) fn ground_name(&mut self, common: &Path) -> Option<String> {
        self.ground(common)?;
        self.fixed.get(common).map(|f| f.ground.name())
    }

    fn drop_fixed(&mut self, common: &Path) {
        if let Some(gone) = self.fixed.remove(common) {
            self.fixed_bytes -= gone.held.values().map(|s| s.size).sum::<usize>();
        }
    }

    /// Keep `rows` when `common` still stands on `generation`; past the byte bound the longest unasked quarter goes.
    fn settle(&mut self, common: &Path, generation: Option<u64>, rows: Vec<(Key, Ran)>) {
        if generation.is_none() || self.ground(common) != generation {
            return;
        }
        let asked = Instant::now();
        let Some(fixed) = self.fixed.get_mut(common) else { return };
        for (key, ran) in rows {
            let size = SETTLED_ROW + key.1.iter().map(String::len).sum::<usize>() + ran.out.len() + ran.err.len();
            self.fixed_bytes += size;
            self.unsaved += size;
            if let Some(old) = fixed.held.insert(key, Settled { ran, asked, size }) {
                self.fixed_bytes -= old.size;
            }
        }
        self.fit();
    }

    /// Past the byte bound the longest unasked go, down to three quarters of it.
    fn fit(&mut self) {
        let cap = self.bounds.kept_bytes;
        if self.fixed_bytes <= cap {
            return;
        }
        self.shed(|s| s.size <= cap);
        let mut held: Vec<(Instant, usize)> = self.fixed.values().flat_map(|f| f.held.values().map(|s| (s.asked, s.size))).collect();
        held.sort_unstable_by(|a, b| b.cmp(a));
        let Some(&(_, newest)) = held.first() else { return };
        let low = newest.max(cap / 4 * 3);
        let mut sum = 0;
        let Some(&(past, _)) = held.iter().find(|(_, size)| { sum += size; sum > low }) else { return };
        let mut room = low - held.iter().filter(|(asked, _)| *asked > past).map(|(_, size)| size).sum::<usize>();
        self.shed(|s| s.asked > past || (s.asked == past && room.checked_sub(s.size).map(|left| room = left).is_some()));
    }

    fn shed(&mut self, mut stays: impl FnMut(&Settled) -> bool) {
        for fixed in self.fixed.values_mut() {
            fixed.held.retain(|_, s| stays(s));
        }
        self.fixed_bytes = self.fixed.values().flat_map(|f| f.held.values().map(|s| s.size)).sum();
    }

    /// Once per `work.git_kept_s`, the fixed answers nobody asked for in [`UNASKED_TIMES`] of it go.
    fn sweep(&mut self) {
        let kept_for = self.bounds.kept_for;
        if self.swept.elapsed() >= kept_for {
            self.swept = Instant::now();
            self.shed(|s| s.asked.elapsed() < if s.size > SAVED_ROW_MAX { kept_for } else { kept_for * UNASKED_TIMES });
        }
    }

    /// The fixed answers to write to disk now, when enough of them are new.
    pub(crate) fn take_unsaved(&mut self) -> Option<Saved> {
        if self.unsaved == 0 || (self.unsaved * SAVE_SHARE < self.fixed_bytes && self.unsaved_rooms < SAVE_ROOMS) {
            return None;
        }
        (self.unsaved, self.unsaved_rooms) = (0, 0);
        let row = |(key, s): (&Key, &Settled)| {
            let (cwd, args, stdin) = key;
            (stdin.is_none() && s.size <= SAVED_ROW_MAX).then(|| (cwd.clone(), args.clone(), s.ran.code, s.ran.out.clone(), s.ran.err.clone()))
        };
        let repos = self
            .fixed
            .iter()
            .map(|(common, f)| SavedRepo { common: common.clone(), ground: f.ground.name(), rows: f.held.iter().filter_map(row).collect() })
            .collect();
        Some(Saved { v: saved_version(), repos })
    }

    /// Take back what another process saved, for each repository that still stands on the same ground.
    pub(crate) fn adopt(&mut self, saved: Saved) {
        if saved.v != saved_version() {
            return;
        }
        let unsaved = self.unsaved;
        for repo in saved.repos {
            let generation = self.ground(&repo.common);
            let Some(fixed) = self.fixed.get(&repo.common).filter(|f| f.ground.name() == repo.ground) else { continue };
            let rows = repo
                .rows
                .into_iter()
                .map(|(cwd, args, code, out, err)| ((cwd, args, None), Ran { code, out, err }))
                .filter(|(key, _)| !fixed.held.contains_key(key))
                .collect();
            self.settle(&repo.common, generation, rows);
        }
        self.unsaved = unsaved;
    }

    /// One git call about named objects alone (crate::vcs decides which are): its answer stands while `common`'s ground
    /// does. Only an answer that stands is kept ([`answered`]).
    pub fn run_fixed(&mut self, git: &Git, common: &Path, cwd: &Path, args: &[&str], how: How) -> Ran {
        self.sweep();
        let generation = self.ground(common);
        let key = key(cwd, args, how);
        if let Some(held) = self.fixed.get_mut(common).and_then(|f| f.held.get_mut(&key)) {
            held.asked = Instant::now();
            return held.ran.clone();
        }
        self.started += 1;
        let ran = git.call(cwd, args, how);
        if answered(args, &ran) {
            self.settle(common, generation, vec![(key, ran.clone())]);
        }
        ran
    }

    /// The facts of `kind` kept for `names`, with the generation they stand on: what `learn` takes back beside the
    /// facts read for the names that had none.
    pub fn facts(&mut self, common: &Path, kind: &str, names: &[&str]) -> (Option<u64>, Vec<Option<String>>) {
        self.sweep();
        let generation = self.ground(common);
        let now = Instant::now();
        let mut fixed = self.fixed.get_mut(common);
        let found = names
            .iter()
            .map(|name| {
                let held = fixed.as_mut()?.held.get_mut(&fact_key(kind, name))?;
                held.asked = now;
                Some(held.ran.out.clone())
            })
            .collect();
        (generation, found)
    }

    pub fn learn(&mut self, common: &Path, kind: &str, generation: Option<u64>, facts: Vec<(String, String)>) {
        let rows = facts.into_iter().map(|(name, out)| (fact_key(kind, &name), Ran { code: 0, out, err: String::new() })).collect();
        self.settle(common, generation, rows);
    }

    /// One room's status, read by a git process of its own.
    pub(crate) fn learn_room(&mut self, common: &Path, kind: &str, generation: Option<u64>, room: &str, status: String) {
        self.learn(common, kind, generation, vec![(room.to_owned(), status)]);
        self.unsaved_rooms += 1;
    }

    /// Phase 1 of a split kept read: drain inotify, check for a fresh hit, or arm watches for a lock-free miss.
    pub(crate) fn begin(&mut self, cwd: &Path, args: &[&str], deps: impl FnOnce() -> Vec<Dep>, how: How) -> Begin {
        self.drain();
        self.expire();
        let key = key(cwd, args, how);
        if let Some(held) = self.held.get(&key) {
            if self.fresh(held) {
                return Begin::Hit(held.ran.clone());
            }
        }
        let before = self.prepare(&key, deps);
        Begin::Miss(PendingRun {
            key,
            before,
            epoch: self.epoch,
            file_bytes: self.bounds.file_bytes,
        })
    }

    /// Phase 2 of a split kept read: commit the answer produced lock-free if nothing moved while it ran.
    pub(crate) fn finish(&mut self, pending: PendingRun, ran: Ran, ran_git: bool) -> Ran {
        if ran_git {
            self.started += 1;
        }
        self.drain();
        // If an inotify overflow (`forget`) cleared every claim while the lock was yielded, do not release
        // directories that belong to the newer epoch.
        if pending.epoch != self.epoch {
            return ran;
        }
        if self.held.contains_key(&pending.key) {
            self.drop_held(&pending.key);
            self.order.retain(|k| k != &pending.key);
        }
        let Some(rests) = pending.before else { return ran };
        let anchors = anchors(&rests).into_iter().filter_map(|d| self.claims.get(&d).map(|claim| (d, claim.id))).collect();
        let held = Held {
            ran: ran.clone(),
            rests,
            anchors,
            epoch: pending.epoch,
            at: Instant::now(),
            size: ran.out.len() + ran.err.len(),
        };
        if !self.fresh(&held) {
            self.release(&held.rests);
            return ran;
        }
        self.bytes += held.size;
        self.order.push_back(pending.key.clone());
        self.held.insert(pending.key, held);
        while self.bytes > self.bounds.kept_bytes {
            let Some(old) = self.order.pop_front() else { break };
            self.drop_held(&old);
        }
        ran
    }

    /// Release watches claimed by `begin` when the lock-free read aborts before `finish`.
    pub(crate) fn abort(&mut self, pending: PendingRun) {
        if pending.epoch == self.epoch {
            if let Some(rests) = pending.before {
                self.release(&rests);
            }
        }
    }

    /// One git call: the kept answer when nothing it rests on moved, else a run whose answer is kept when every
    /// dependency was watched before it began and none moved while it ran. `deps` is asked only on a miss, and a
    /// recent refusal reads live without walking again unless it was for capacity and there is more room now.
    pub fn run(&mut self, git: &Git, cwd: &Path, args: &[&str], deps: impl FnOnce() -> Vec<Dep>, how: How) -> Ran {
        let pending = match self.begin(cwd, args, deps, how) {
            Begin::Hit(ran) => return ran,
            Begin::Miss(pending) => pending,
        };
        // A question the repository's own files answer is read here (crate::gitfiles); git is started for the rest.
        let (ran, ran_git) = match crate::gitfiles::answer(cwd, args, how, pending.file_bytes) {
            Some(read) => (read, false),
            None => (git.call_exec(cwd, args, how), true),
        };
        self.finish(pending, ran, ran_git)
    }
}

/// The ground's config is read even where `work.git_file_bytes` 0 sends every question to git: it is a check, not an answer.
const MIN_CONFIG_BYTES: usize = 16 << 20;

/// Whether `ran` is git's answer about the objects: exit 0, the 1 with which a merge base says no, or the 1 with which a
/// merge says conflict and names the tree it wrote. Any other 1 can be an object a fetch has yet to bring.
pub(crate) fn answered(args: &[&str], ran: &Ran) -> bool {
    match (ran.code, args.first()) {
        (0, _) | (1, Some(&"merge-base")) => true,
        (1, Some(&"merge-tree")) => !ran.out.trim().is_empty(),
        _ => false,
    }
}

fn key(cwd: &Path, args: &[&str], how: How) -> Key {
    (
        cwd.to_path_buf(),
        args.iter().map(|a| a.to_string()).chain([format!("raw={}", how.raw)]).collect(),
        how.stdin.map(<[u8]>::to_vec),
    )
}

fn fact_key(kind: &str, name: &str) -> Key {
    (PathBuf::new(), vec![kind.to_owned(), name.to_owned()], None)
}

/// A directory's (device, inode), never through a link.
fn identity(dir: &Path) -> Option<(u64, u64)> {
    std::fs::symlink_metadata(dir).ok().filter(|m| m.is_dir()).map(|m| (m.dev(), m.ino()))
}

/// The dependency directories whose own parent is not watched whole for this answer: a rename or replacement of any
/// other one is an event in its parent, which the answer rests on; these are checked by inode on every hit. A parent
/// watched only for named entries (the common dir, for its config and packed-refs) covers nothing below it.
fn anchors(rests: &[Rest]) -> Vec<Arc<Path>> {
    let whole: std::collections::HashSet<&Path> = rests.iter().filter(|r| r.part == Part::Whole).map(|r| &*r.dir).collect();
    folders(rests).filter(|d| d.parent().is_none_or(|p| !whole.contains(p))).cloned().collect()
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
    let entries = crate::gitread::parse_config(&body)?;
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

/// What says that a room nobody holds was not worked in: its index, its HEAD and the commit that names, its own folder,
/// and the files that say what git leaves out of it. A few stats, and no watch on any of its folders.
#[derive(Debug, PartialEq)]
pub(crate) struct RoomMarks {
    pub name: String,
    /// How long ago the newest of them moved.
    quiet: Duration,
}

impl RoomMarks {
    /// None when the room is not to be judged by them: no index or HEAD, or submodules, whose files lie elsewhere.
    pub(crate) fn of(common: &Path, gitdir: &Path, room: &Path) -> Option<RoomMarks> {
        if room.join(".gitmodules").exists() {
            return None;
        }
        let head = String::from_utf8(fleetd_infra::fs::read_no_follow(&gitdir.join("HEAD"), 4096, false).ok()?.0).ok()?;
        let tip = match head.trim().strip_prefix("ref: ") {
            Some(name) if Path::new(name).components().all(|c| matches!(c, std::path::Component::Normal(_))) => common.join(name),
            Some(_) => return None,
            None => gitdir.join("HEAD"),
        };
        let tip = if tip.is_file() { tip } else { common.join("packed-refs") };
        let mut moved = vec![gitdir.join("index"), gitdir.join("HEAD"), room.to_path_buf(), tip];
        if gitdir != common {
            moved.push(gitdir.to_path_buf());
        }
        let stamps: Vec<Stamp> = moved.iter().map(|p| stamp(p)).collect();
        if stamps.iter().any(Option::is_none) {
            return None;
        }
        let newest = moved.iter().filter_map(|p| std::fs::symlink_metadata(p).ok()?.modified().ok()).max()?;
        let rules = [
            common.join("info/exclude"),
            gitdir.join("info/sparse-checkout"),
            gitdir.join("config.worktree"),
            gitdir.join("locked"),
        ]
        .map(|p| stamp(&p));
        let name = fleetd_infra::crypto::sha256_hex(format!("{stamps:?}{rules:?}").as_bytes());
        // fail-open-allow: a mark in the future says it moved just now.
        Some(RoomMarks { name, quiet: newest.elapsed().unwrap_or_default() })
    }

    /// How long a status read of the room is believed while the marks stand: a write deep in it moves none of them, so
    /// half as long as it has been quiet, at least `work.git_kept_s` and at most a day.
    pub(crate) fn believed(&self, kept_for: Duration) -> Duration {
        (self.quiet / 2).min(QUIET_MAX).max(kept_for)
    }
}

#[derive(Debug, PartialEq)]
pub(crate) struct HeadMarks {
    pub name: String,
}

impl HeadMarks {
    /// The marks' name from three stats; None when none of the three can be stat'd — a room whose gitdir is gone
    /// is not to be judged by them.
    pub(crate) fn of(gitdir: &Path) -> Option<HeadMarks> {
        let stamps = [
            stamp(&gitdir.join("HEAD")),
            stamp(&gitdir.join("logs").join("HEAD")),
            stamp(&gitdir.join("index")),
        ];
        if stamps.iter().all(Option::is_none) {
            return None;
        }
        Some(HeadMarks { name: fleetd_infra::crypto::sha256_hex(format!("{stamps:?}").as_bytes()) })
    }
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
    fn an_answer_about_named_objects_stands_while_it_is_asked_for_and_the_ground_does_not_move() {
        let r = scratch("fixed");
        repo(&r);
        let common = r.join(".git");
        let head = sh(&r, &["rev-parse", "HEAD"]);
        let git = Git { timeout: Duration::from_secs(30) };
        let mut kept = kept();
        let asks = |kept: &mut Kept| {
            let before = kept.started;
            let ran = kept.run_fixed(&git, &common, &r, &["rev-list", &head], How { read: true, ..How::default() });
            assert_eq!((ran.code, ran.out.as_str()), (0, head.as_str()));
            kept.started - before
        };
        assert_eq!((asks(&mut kept), asks(&mut kept)), (1, 0));

        // Asked again within each kept time, it outlives any number of them; the store that ended each at 900 s ran git
        // again for every one of a board's questions four times an hour.
        for _ in 0..3 {
            let part = kept.bounds.kept_for * 2 / 3;
            kept.swept -= part;
            for held in kept.fixed.values_mut().flat_map(|f| f.held.values_mut()) {
                held.asked -= part;
            }
            assert_eq!(asks(&mut kept), 0);
        }
        let past = kept.bounds.kept_for * UNASKED_TIMES;
        kept.swept -= past;
        for held in kept.fixed.values_mut().flat_map(|f| f.held.values_mut()) {
            held.asked -= past;
        }
        assert_eq!(asks(&mut kept), 1, "nobody asked for many kept times");

        // A lost event queue is nothing to it, nor is a lane's own config section.
        kept.forget();
        sh(&r, &["config", "branch.lane/a.fabLeaseHolder", "seat-a"]);
        assert_eq!(asks(&mut kept), 0);
        sh(&r, &["config", "diff.renames", "false"]);
        assert_eq!(asks(&mut kept), 1, "a setting git may read for the answer");
        std::fs::write(common.join("info/grafts"), "").unwrap();
        assert_eq!(asks(&mut kept), 1, "a graft");

        // What was read across a change is not kept.
        let (was, _) = kept.facts(&common, "kind", &["name"]);
        sh(&r, &["config", "diff.renames", "true"]);
        kept.learn(&common, "kind", was, vec![("name".into(), "old".into())]);
        assert_eq!(kept.facts(&common, "kind", &["name"]).1, [None]);

        // An object git does not have yet is asked again: a fetch brings it.
        std::fs::write(r.join("late"), "late\n").unwrap();
        let late = sh(&r, &["hash-object", "late"]);
        let mut has = || kept.run_fixed(&git, &common, &r, &["cat-file", "-e", &late], How { read: true, ..How::default() }).code;
        assert_eq!(has(), 1);
        sh(&r, &["hash-object", "-w", "late"]);
        assert_eq!(has(), 0);
        // A merge that conflicts says so with 1 and the tree it wrote; with 1 and no word, git had no object to merge.
        let absent = "0123456789abcdef0123456789abcdef01234567";
        let mut merges = || {
            let before = kept.started;
            let ran = kept.run_fixed(&git, &common, &r, &["merge-tree", "--write-tree", absent, &head], How { read: true, ..How::default() });
            assert_eq!((ran.code, ran.out.as_str()), (1, ""), "{}", ran.err);
            kept.started - before
        };
        assert_eq!((merges(), merges()), (1, 1));

        // The settings' own way back: no bytes, or no time, keeps nothing and serves nothing kept before.
        for none in [Bounds { kept_bytes: 0, ..kept.bounds }, Bounds { kept_for: Duration::ZERO, ..kept.bounds }] {
            let was = kept.bounds;
            asks(&mut kept);
            kept.set_bounds(none);
            assert_eq!((asks(&mut kept), asks(&mut kept)), (1, 1));
            kept.set_bounds(was);
            assert_eq!((asks(&mut kept), asks(&mut kept)), (1, 0));
        }

        kept.bounds.kept_bytes = 4 * SETTLED_ROW;
        let (now, _) = kept.facts(&common, "kind", &[]);
        for i in 0..64 {
            kept.learn(&common, "kind", now, vec![(i.to_string(), i.to_string())]);
        }
        assert!(kept.fixed_bytes <= kept.bounds.kept_bytes);
        assert_eq!(kept.fixed_bytes, kept.fixed.values().flat_map(|f| f.held.values()).map(|s| s.size).sum::<usize>());
        assert_eq!(kept.facts(&common, "kind", &["63"]).1, [Some("63".to_owned())], "the newest stays");
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn a_room_is_believed_for_half_as_long_as_it_has_been_quiet() {
        let (hour, kept_for) = (Duration::from_secs(3600), Duration::from_secs(900));
        let believed = |quiet| RoomMarks { name: String::new(), quiet }.believed(kept_for);
        assert_eq!([Duration::ZERO, hour / 4, hour * 8, hour * 1000].map(believed), [kept_for, kept_for, hour * 4, QUIET_MAX]);
    }

    /// A restart adopts a repository's answers at one instant.
    #[test]
    fn a_restart_over_the_cap_keeps_what_fits() {
        let r = scratch("over-cap");
        repo(&r);
        let common = r.join(".git");
        let mut first = kept();
        let (now, _) = first.facts(&common, "kind", &[]);
        first.learn(&common, "kind", now, (0..64).map(|n| (format!("path {n}"), "x".repeat(4096))).collect());
        let saved: Saved = serde_json::from_slice(&serde_json::to_vec(&first.take_unsaved().expect("new answers")).unwrap()).unwrap();
        let mut next = Kept::new(Bounds { kept_bytes: 128 * 1024, ..kept().bounds });
        next.adopt(saved);
        assert!(next.fixed_bytes <= 128 * 1024, "{} bytes past the cap", next.fixed_bytes);
        assert!(next.fixed_bytes > 64 * 1024, "a restart kept only {} bytes of a cap of 131072", next.fixed_bytes);
        let _ = std::fs::remove_dir_all(&r);
    }

    /// What a release does to the front: another process, the same repository.
    #[test]
    fn a_saved_answer_is_taken_back_on_its_own_ground_by_its_own_judge() {
        let r = scratch("saved");
        repo(&r);
        let common = r.join(".git");
        let head = sh(&r, &["rev-parse", "HEAD"]);
        let git = Git { timeout: Duration::from_secs(30) };
        let asks = |kept: &mut Kept| {
            let before = kept.started;
            kept.run_fixed(&git, &common, &r, &["rev-list", &head], How { read: true, ..How::default() });
            kept.started - before
        };
        let mut first = kept();
        asks(&mut first);
        let (now, _) = first.facts(&common, "kind", &[]);
        first.learn(&common, "kind", now, vec![("name".into(), "fact".into()), ("long".into(), "x".repeat(SAVED_ROW_MAX))]);
        let bytes = serde_json::to_vec(&first.take_unsaved().expect("new answers")).unwrap();
        assert!(bytes.len() < SAVED_ROW_MAX, "the long one is asked again: {} bytes", bytes.len());
        assert!(first.take_unsaved().is_none(), "nothing new, nothing written");
        first.learn(&common, "kind", now, vec![("one more".into(), String::new())]);
        assert!(first.take_unsaved().is_none(), "one answer more does not write all of them again");
        // A room's status is a few bytes and a walk of its files: enough of them are written whatever they weigh.
        first.learn(&common, "kind", now, (0..8).map(|n| (format!("bulk {n}"), "x".repeat(SAVED_ROW_MAX - 1024))).collect());
        assert!(first.take_unsaved().is_some());
        for n in 0..SAVE_ROOMS {
            assert!(first.take_unsaved().is_none(), "{n} rooms");
            first.learn_room(&common, "room", now, &n.to_string(), String::new());
        }
        let rooms: Saved = serde_json::from_slice(&serde_json::to_vec(&first.take_unsaved().expect("the rooms are written")).unwrap()).unwrap();
        let mut after = kept();
        after.adopt(rooms);
        assert!((0..SAVE_ROOMS).all(|n| after.facts(&common, "room", &[&n.to_string()]).1 == [Some(String::new())]), "a restart reads no room again");
        assert!(first.take_unsaved().is_none(), "written once");

        let restart = |change: &dyn Fn(&mut Saved)| {
            let mut saved: Saved = serde_json::from_slice(&bytes).unwrap();
            change(&mut saved);
            let mut next = kept();
            next.adopt(saved);
            next
        };
        let mut next = restart(&|_| {});
        assert_eq!(asks(&mut next), 0);
        assert_eq!(next.facts(&common, "kind", &["name"]).1, [Some("fact".to_owned())]);
        assert!(next.take_unsaved().is_none(), "what was read back is not new");
        assert_eq!(asks(&mut restart(&|s| s.v = "another judge".into())), 1);
        assert_eq!(asks(&mut restart(&|s| s.repos[0].ground = "another ground".into())), 1);
        let mut small = Kept::new(Bounds { kept_bytes: 0, ..kept().bounds });
        small.adopt(serde_json::from_slice(&bytes).unwrap());
        assert_eq!((small.fixed_bytes, asks(&mut small)), (0, 1), "keeping switched off");

        std::fs::write(common.join("info/grafts"), "").unwrap();
        assert_eq!(asks(&mut restart(&|_| {})), 1, "a graft made while no one watched");
        let _ = std::fs::remove_dir_all(&r);
    }

    /// Another repository placed at the same path (recreated or linked) or one whose alternates moved must never
    /// inherit settled answers from the old repository — neither in process nor after a restart from disk.
    #[test]
    fn a_replaced_repository_or_changed_alternates_never_inherits_settled_answers() {
        let base = scratch("replaced-ground");
        let r = base.join("repo");
        repo(&r);
        let common = r.join(".git");
        let head1 = sh(&r, &["rev-parse", "HEAD"]);
        let git = Git { timeout: Duration::from_secs(30) };

        let mut first = kept();
        let got = first.run_fixed(&git, &common, &r, &["rev-list", &head1], How { read: true, ..How::default() });
        assert_eq!((got.code, got.out.as_str()), (0, head1.as_str()));
        let bytes = serde_json::to_vec(&first.take_unsaved().expect("saved from repo 1")).unwrap();

        // Replace `r` with another repository at the exact same path (identical default config, no marks).
        std::fs::rename(&r, base.join("repo-old")).unwrap();
        std::fs::create_dir_all(&r).unwrap();
        sh(&r, &["init", "-q"]);
        let live_after = first.run_fixed(&git, &common, &r, &["rev-list", &head1], How { read: true, ..How::default() });
        assert_ne!(live_after.code, 0, "in-process kept answered for another repository: {live_after:?}");

        let mut restarted = kept();
        restarted.adopt(serde_json::from_slice(&bytes).unwrap());
        let before = restarted.started;
        let cold_after = restarted.run_fixed(&git, &common, &r, &["rev-list", &head1], How { read: true, ..How::default() });
        assert_eq!(restarted.started - before, 1, "checkpoint answered for another repository at the same path");
        assert_ne!(cold_after.code, 0, "repo 2 does not hold repo 1's commit: {cold_after:?}");

        // A symlinked checkout path retargeted to another repository must likewise reject the saved answers.
        let repo_a = base.join("repo-a");
        let repo_b = base.join("repo-b");
        repo(&repo_a);
        std::fs::create_dir_all(&repo_b).unwrap();
        sh(&repo_b, &["init", "-q"]);
        let head_a = sh(&repo_a, &["rev-parse", "HEAD"]);
        let link = base.join("cur");
        std::os::unix::fs::symlink(&repo_a, &link).unwrap();
        let link_common = link.join(".git");
        let mut sym_first = kept();
        assert_eq!(sym_first.run_fixed(&git, &link_common, &link, &["rev-list", &head_a], How { read: true, ..How::default() }).code, 0);
        let sym_bytes = serde_json::to_vec(&sym_first.take_unsaved().expect("saved via link")).unwrap();
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&repo_b, &link).unwrap();
        let mut sym_next = kept();
        sym_next.adopt(serde_json::from_slice(&sym_bytes).unwrap());
        let sym_after = sym_next.run_fixed(&git, &link_common, &link, &["rev-list", &head_a], How { read: true, ..How::default() });
        assert_ne!(sym_after.code, 0, "retargeted symlink inherited repo-a's saved answer: {sym_after:?}");

        // Removing objects/info/alternates removes objects that used to resolve; saved answers must not outlive it.
        let alt_src = base.join("alt-src");
        let alt_dst = base.join("alt-dst");
        repo(&alt_src);
        let alt_head = sh(&alt_src, &["rev-parse", "HEAD"]);
        std::fs::create_dir_all(&alt_dst).unwrap();
        sh(&alt_dst, &["init", "-q"]);
        let alt_file = alt_dst.join(".git/objects/info/alternates");
        std::fs::write(&alt_file, format!("{}\n", alt_src.join(".git/objects").display())).unwrap();
        let alt_common = alt_dst.join(".git");
        let mut alt_first = kept();
        assert_eq!(alt_first.run_fixed(&git, &alt_common, &alt_dst, &["cat-file", "-e", &alt_head], How { read: true, ..How::default() }).code, 0);
        let alt_bytes = serde_json::to_vec(&alt_first.take_unsaved().expect("saved with alternates")).unwrap();
        std::fs::remove_file(&alt_file).unwrap();
        let mut alt_next = kept();
        alt_next.adopt(serde_json::from_slice(&alt_bytes).unwrap());
        let alt_after = alt_next.run_fixed(&git, &alt_common, &alt_dst, &["cat-file", "-e", &alt_head], How { read: true, ..How::default() });
        assert_ne!(alt_after.code, 0, "removed alternates still answered exit 0 from saved checkpoint: {alt_after:?}");

        let _ = std::fs::remove_dir_all(&base);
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
        assert_eq!(kept.started, started, "the new room is kept in the freed slot");
        assert_eq!(kept.held.len(), 1, "the old answer went with its folder");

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
    fn a_room_that_was_closed_lets_go_of_its_folders_at_once() {
        let t = scratch("closed-room");
        let (closed, open) = (t.join("closed"), t.join("open"));
        room(&closed, 5, true);
        room(&open, 0, true);
        let mut kept = kept_with(10_000, 1 << 20);
        // A first status may write the index of a room this young, and then its answer is not kept and nothing is watched.
        crate::testwait::until("the open room's answer is kept", || {
            status(&mut kept, &open);
            !kept.held.is_empty()
        });
        let one = kept.waiter.as_ref().unwrap().watch_count();
        status(&mut kept, &closed);
        std::fs::remove_dir_all(&closed).unwrap();
        // The kernel may tell of the removal a little later (an_ignored_watch_frees_a_slot...).
        crate::testwait::until("the closed room's watches end", || {
            status(&mut kept, &open);
            kept.waiter.as_ref().unwrap().watch_count() == one
        });
        assert_eq!((kept.held.len(), kept.claims.len(), kept.waiter.as_ref().unwrap().watch_count()), (1, one, one), "nothing is held of the closed room");
    }

    #[test]
    fn a_room_nobody_works_in_any_more_lets_go_of_its_folders_and_each_name_is_held_once() {
        let t = scratch("left-room");
        let r = t.join("left");
        room(&r, 5, true);
        let mut kept = kept_with(10_000, 1 << 20);
        // An answer the room moved under is not kept, and a first status may write the index of a room this young.
        crate::testwait::until("the room's answer is kept", || {
            status(&mut kept, &r);
            !kept.held.is_empty()
        });
        let held = kept.held.values().next().unwrap();
        for dir in folders(&held.rests) {
            assert!(Arc::ptr_eq(dir, kept.claims.get_key_value(dir).unwrap().0), "{dir:?} is a copy");
        }
        kept.let_go(&r, &STATUS, RAW);
        assert_eq!((kept.held.len(), kept.order.len(), kept.claims.len(), kept.waiter.as_ref().unwrap().watch_count()), (0, 0, 0, 0));
        assert!(status(&mut kept, &r).contains("u.txt"), "asked again it is read again");
        crate::testwait::until("it is kept again", || rerun(&mut kept, &r) == 0);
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
            if let Some(claim) = kept.claims.get_mut(r.as_path()) {
                claim.any += 1;
            }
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
