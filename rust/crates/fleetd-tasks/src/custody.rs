//! The custody book: who holds which lease, until when.

use fleetd_infra::filecache::FileStamp;
use crate::settings::Settings;
use crate::text::repr;

pub use crate::actuator::Actuator;
use fleetd_infra::fs::{
    open_no_follow, replace_atomic, replace_atomic_checked, LockGuard, ReplaceError, ReplaceOptions,
};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const FENCE: &str = "_fence";

pub type Grant = Map<String, Value>;

pub fn set_end(grant: &mut Grant, now: f64, ttl: u64) -> Result<(), String> {
    set_end_with(grant, now, ttl, monotonic().ok())
}

/// CLOCK_MONOTONIC for a grant's `exp_mono`.
pub fn monotonic() -> Result<f64, String> {
    #[cfg(test)]
    if CLOCK_FAILS.with(std::cell::Cell::get) {
        return Err(CLOCK_UNREAD.into());
    }
    fleetd_infra::time::monotonic_s().map_err(|e| format!("{CLOCK_UNREAD} ({e})"))
}

const CLOCK_UNREAD: &str = "the monotonic clock did not read, and grants require exp_mono; nothing was written";

#[cfg(test)]
thread_local! {
    /// A test's clock that does not read, on its own thread.
    pub(crate) static CLOCK_FAILS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether a write's error says its publication was attempted with an outcome it cannot know (the rename's or the
/// sync's result UNKNOWN), as `Book::change` words it: such a grant may stand, so nothing compensates for it blindly.
/// Every other error of `Book::change` is a clean failure, nothing renamed into the book.
pub fn publication_unknown(why: &str) -> bool {
    why.contains("publication attempted")
}

/// `set_end` over a given monotonic reading (`None`: the clock did not read).
pub(crate) fn set_end_with(grant: &mut Grant, now: f64, ttl: u64, mono: Option<f64>) -> Result<(), String> {
    let mono = mono.ok_or(CLOCK_UNREAD)?;
    let end = |at: f64, clock: &str| {
        Some(at)
            .filter(|at| at.is_finite() && *at >= 0.0)
            .and_then(|at| serde_json::Number::from_f64(at + ttl as f64))
            .map(Value::Number)
            .ok_or_else(|| format!("the {clock} clock read {at}, not a finite count of seconds; nothing was written"))
    };
    let (wall, mono) = (end(now, "wall")?, end(mono, "monotonic")?);
    grant.insert("exp_wall".into(), wall);
    grant.insert("exp_mono".into(), mono);
    Ok(())
}

/// What a read saw of the book: its file's identity, size and change times, and its bytes; `None` when it was absent.
type Source = Option<((u64, u64, u64, i64, i64, i64, i64), Vec<u8>)>;

/// The grants as one read saw them, at one instant.
pub struct Grants {
    pub rows: Map<String, Value>,
    pub now: f64,
}

impl Grants {
    /// A grant's wall-clock end, or None when it carries none.
    pub fn end(grant: &Grant) -> Option<f64> {
        grant.get("exp_wall").and_then(Value::as_f64)
    }

    fn holds(&self, grant: &Grant) -> bool {
        Grants::end(grant).is_some_and(|end| end > self.now)
    }

    /// The live grant on `resource`.
    pub fn live(&self, resource: &str) -> Option<&Grant> {
        self.rows
            .get(resource)
            .and_then(Value::as_object)
            .filter(|g| resource != FENCE && self.holds(g))
    }

    /// Every live grant, by resource.
    pub fn all_live(&self) -> impl Iterator<Item = (&str, &Grant)> {
        self.rows.iter().filter_map(|(r, v)| {
            v.as_object()
                .filter(|g| r != FENCE && self.holds(g))
                .map(|g| (r.as_str(), g))
        })
    }

    pub fn sweep(&mut self) {
        let now = self.now;
        self.rows.retain(|r, v| {
            r == FENCE
                || v.as_object()
                    .and_then(Grants::end)
                    .is_some_and(|end| end > now)
        });
    }

    /// The next fence value, taken.
    pub fn next_fence(&mut self) -> u64 {
        let next = self.rows.get(FENCE).and_then(Value::as_u64).unwrap_or(0) + 1;
        self.rows.insert(FENCE.into(), next.into());
        next
    }

    pub fn holder(&self, grant: &Grant) -> String {
        let word = |k: &str| {
            grant
                .get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown")
                .to_owned()
        };
        let left = (Grants::end(grant).unwrap_or(self.now) - self.now)
            .round()
            .max(0.0);
        format!(
            "{} (session {}, expires in {left}s)",
            word("holder"),
            word("session")
        )
    }
}

/// Bare lane name of a `worktree:<repo>:<lane>` resource, or None for any other resource kind.
pub fn worktree_lane(resource: &str) -> Option<&str> {
    resource
        .strip_prefix("worktree:")
        .and_then(|rest| rest.split_once(':'))
        .map(|(_, lane)| lane)
        .filter(|l| !l.is_empty())
}

/// Every task row id (`task/N`) a lane name cites, in appearance order without duplicates
/// (delegates to the single shared parser in [`fleetd_infra::taskid::lane_task_ids`]).
pub fn lane_task_ids(lane: &str) -> Vec<String> {
    fleetd_infra::taskid::lane_task_ids(lane)
}

/// Every explicit task row id (`task/N`) named in prose/brief text
/// (delegates to the single shared parser in [`fleetd_infra::taskid::explicit_task_ids`]).
pub fn explicit_task_ids(text: &str) -> Vec<String> {
    fleetd_infra::taskid::explicit_task_ids(text)
}

pub fn brief_task_ids(description: &str, prompt: &str) -> Vec<String> {
    let ids = lane_task_ids(description);
    if !ids.is_empty() {
        return ids;
    }
    let stripped: String = prompt
        .lines()
        .map(|l| l.split("PRIOR-ART").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n");
    let prompt = stripped.as_str();
    // Find the earliest `lane/<name>` token in `prompt` that cites a task row.
    let bytes = prompt.as_bytes();
    let mut i = 0;
    let mut first_lane: Option<(usize, Vec<String>)> = None;
    while i + 5 < bytes.len() {
        let prev = i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || matches!(bytes[i - 1], b'_' | b'/' | b'.' | b'-'));
        if !prev && bytes[i..].starts_with(b"lane/") && bytes[i + 5].is_ascii_alphanumeric() {
            let mut j = i + 6;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || matches!(bytes[j], b'.' | b'_' | b'-')) {
                j += 1;
            }
            let lane_ids = lane_task_ids(&prompt[i..j]);
            if !lane_ids.is_empty() {
                first_lane = Some((i, lane_ids));
                break;
            }
            i = j;
            continue;
        }
        i += 1;
    }
    let before_lane = first_lane.as_ref().map_or(prompt, |(pos, _)| &prompt[..*pos]);
    if let Some(first) = explicit_task_ids(before_lane).into_iter().next() {
        return vec![first];
    }
    if let Some((_, lane_ids)) = first_lane {
        return lane_ids;
    }
    Vec::new()
}

/// Every task row id (`task/N`) a lane grant serves: its explicit `task` binding plus every task id its lane name cites.
pub fn grant_task_ids(lane: &str, explicit_task: Option<&str>) -> Vec<String> {
    let mut ids = Vec::new();
    if let Some(t) = explicit_task.map(str::trim) {
        if let Some(digits) = t.strip_prefix("task/").filter(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit())) {
            if let Ok(n) = digits.parse::<u64>() {
                if n > 0 {
                    ids.push(format!("task/{n}"));
                }
            }
        }
    }
    for id in lane_task_ids(lane) {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids
}

const GRANTS_RAW_CACHE_MAX: usize = 16;

type GrantsRawEntry = (fleetd_infra::filecache::FileStamp, std::sync::Arc<Map<String, Value>>, u64);

#[derive(Default)]
struct GrantsRawCache {
    tick: u64,
    entries: std::collections::HashMap<PathBuf, GrantsRawEntry>,
}

static GRANTS_RAW_CACHE: std::sync::OnceLock<std::sync::Mutex<GrantsRawCache>> = std::sync::OnceLock::new();

fn grants_raw_cache() -> &'static std::sync::Mutex<GrantsRawCache> {
    GRANTS_RAW_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            let r = fleetd_infra::heap::Reading::new(
                "tasks.custody.grants_raw",
                "custody.rs:GRANTS_RAW_CACHE",
                "stamp-keyed parsed custody grants cache",
            )
            .bound(GRANTS_RAW_CACHE_MAX);
            Some(vec![r.read(grants_raw_cache(), |r, c| r.entries(c.entries.len()))])
        });
        std::sync::Mutex::new(GrantsRawCache::default())
    })
}

/// Shared parsed lease-book map under `global`: absent is empty, any symlink/unreadable/malformed book is `Err`.
/// Settled regular books are served from a bounded stamp-keyed cache without re-decoding JSON.
pub fn read_grants_raw_arc(global: &Path) -> Result<std::sync::Arc<Map<String, Value>>, String> {
    let book = fleetd_infra::claimsbook::path(global)?;
    let pre_stamp = fleetd_infra::filecache::FileStamp::of_file(&book);
    if let Some(stamp) = pre_stamp.filter(fleetd_infra::filecache::FileStamp::settled) {
        if let Ok(mut guard) = grants_raw_cache().lock() {
            if guard.entries.get(&book).is_some_and(|(s, _, _)| *s == stamp) {
                guard.tick = guard.tick.wrapping_add(1);
                let tick = guard.tick;
                if let Some(entry) = guard.entries.get_mut(&book) {
                    entry.2 = tick;
                    return Ok(std::sync::Arc::clone(&entry.1));
                }
            }
        }
    }
    let map: Map<String, Value> = match fleetd_infra::filecache::read_bounded(&book, 16 << 20) {
        Ok(bytes) => fleetd_infra::json::decode(&bytes).map_err(|e| format!("the lease book did not read: {e}"))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Ok(mut guard) = grants_raw_cache().lock() {
                guard.entries.remove(&book);
            }
            return Ok(std::sync::Arc::new(Map::new()));
        }
        Err(e) => {
            if let Ok(mut guard) = grants_raw_cache().lock() {
                guard.entries.remove(&book);
            }
            return Err(format!("the lease book did not read: {e}"));
        }
    };
    let arc = std::sync::Arc::new(map);
    if let Some(stamp) = pre_stamp.filter(fleetd_infra::filecache::FileStamp::settled) {
        if fleetd_infra::filecache::FileStamp::of_file(&book) == Some(stamp) {
            if let Ok(mut guard) = grants_raw_cache().lock() {
                if !guard.entries.contains_key(&book) && guard.entries.len() >= GRANTS_RAW_CACHE_MAX {
                    if let Some(oldest) = guard.entries.iter().min_by_key(|(_, (_, _, t))| *t).map(|(k, _)| k.clone()) {
                        guard.entries.remove(&oldest);
                    }
                }
                guard.tick = guard.tick.wrapping_add(1);
                let tick = guard.tick;
                guard.entries.insert(book, (stamp, std::sync::Arc::clone(&arc), tick));
            }
        }
    }
    Ok(arc)
}

/// Raw lease-book map under `global`: absent is empty, any symlink/unreadable/malformed book is `Err`.
pub fn read_grants_raw(global: &Path) -> Result<Map<String, Value>, String> {
    Ok((*read_grants_raw_arc(global)?).clone())
}

pub struct Book {
    path: PathBuf,
    lock: PathBuf,
    /// Its historical name, `<book dir>/<book>.lock`: the same inode, or the two clients do not exclude each other.
    alias: PathBuf,
    wait: Duration,
    poll: Duration,
}

impl Book {
    /// The file the book is read from (the path the claims are read from; a guard takes it from here, never a written path).
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn open(root: &Path, settings: &Settings) -> Book {
        let path = root.join(&settings.claims_file);
        let dir = path.parent().unwrap_or(root).to_path_buf();
        let name = path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        Book {
            lock: dir.join("state").join("lock").join(format!("{name}.lock")),
            alias: dir.join(format!("{name}.lock")),
            path,
            wait: settings.ledger.lock_wait,
            poll: settings.ledger.lock_poll,
        }
    }

    fn hold(&self) -> Result<LockGuard, String> {
        let unknown = |what: String| format!("the custody book's lock {}: {what}; custody UNKNOWN", self.lock.display());
        let folder = self.lock.parent().unwrap_or(&self.path);
        fleetd_infra::fs::create_private_dirs(folder).map_err(|e| unknown(format!("its folder was not made ({e})")))?;
        let link = |from: &Path, to: &Path| match std::fs::hard_link(from, to) {
            Ok(()) => Ok(()),
            Err(e) if matches!(e.kind(), std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::NotFound) => Ok(()),
            Err(e) => Err(unknown(format!("{} did not link ({e})", to.display()))),
        };
        link(&self.alias, &self.lock)?;
        let held = LockGuard::exclusive_until(&self.lock, lock_deadline(self.wait), self.poll)
            .map_err(|e| format!("the custody book's lock was not had ({e})"))?;
        link(&self.lock, &self.alias)?;
        self.still_held(&held)?;
        Ok(held)
    }

    fn still_held(&self, held: &LockGuard) -> Result<(), String> {
        if held.names(&self.lock).unwrap_or(false) && held.names(&self.alias).unwrap_or(false) {
            return Ok(());
        }
        Err(format!(
            "the custody book's lock {}: it and {} are no longer one held file, so concurrent writers would not be excluded; custody UNKNOWN",
            self.lock.display(),
            self.alias.display()
        ))
    }

    fn capture(&self) -> Result<Source, String> {
        match fleetd_infra::fs::capture_no_follow(&self.path) {
            Ok((bytes, m)) => Ok(Some(((m.dev(), m.ino(), m.size(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec()), bytes))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("claim state is unreadable: {} ({e}; a link is never followed)", self.path.display())),
        }
    }

    /// The grants now.
    pub fn read(&self) -> Result<Grants, String> {
        let pre_stamp = match std::fs::symlink_metadata(&self.path) {
            Ok(m) if m.file_type().is_file() => Some(FileStamp::from_meta(&m)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                book_cache_remove(&self.path);
                return Ok(Grants { rows: Map::new(), now: crate::clock::now() });
            }
            _ => {
                book_cache_remove(&self.path);
                None
            }
        };
        if let Some(stamp) = pre_stamp {
            let mut held = book_cache().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = held.iter().position(|(p, e)| {
                p == &self.path && e.stamp == stamp && (e.own_write || stamp.settled())
            }) {
                fleetd_infra::filecache::touch(&mut held, pos);
                let rows = Arc::clone(&held.last().expect("touched entry").1.rows);
                return Ok(Grants { rows: (*rows).clone(), now: crate::clock::now() });
            }
        }
        let source = self.capture()?;
        let grants = Book::decode(source.as_ref().map(|(_, bytes)| bytes.as_slice()))?;
        if let Some(stamp) = pre_stamp.filter(|s| source.is_some() && s.settled() && regular_stamp(&self.path) == Some(*s)) {
            book_cache_put(self.path.clone(), stamp, Arc::new(grants.rows.clone()), false);
        } else if source.is_none() {
            book_cache_remove(&self.path);
        }
        Ok(grants)
    }

    fn decode(bytes: Option<&[u8]>) -> Result<Grants, String> {
        let value: Value = match bytes {
            Some(bytes) => fleetd_infra::json::decode_strict(bytes)
                .map_err(|e| format!("claim state is unreadable: {e}"))?,
            None => Value::Object(Map::new()),
        };
        let Value::Object(rows) = value else {
            return Err("claim state is unreadable: expected an object".into());
        };
        let mut highest = 0u64;
        let mut any = false;
        for (resource, row) in &rows {
            if resource.as_str() == FENCE {
                continue;
            }
            any = true;
            let valid = !resource.is_empty()
                && row.as_object().is_some_and(|grant| {
                    grant
                        .get("holder")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty())
                        && grant.get("session").is_none_or(|s| s.is_null() || s.is_string())
                        && grant
                            .get("lease")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.is_empty())
                        && grant.get("fence").and_then(Value::as_u64).is_some_and(|f| f > 0)
                        && grant.get("exp_wall").and_then(Value::as_f64).is_some()
                        && grant.get("exp_mono").is_none_or(Value::is_number)
                        && grant
                            .get("ts")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.is_empty())
                });
            if !valid {
                return Err("claim state is unreadable: malformed claim row".into());
            }
            highest = highest.max(
                row.get("fence")
                    .and_then(Value::as_u64)
                    .expect("a validated fence"),
            );
        }
        match rows.get(FENCE) {
            Some(fence) => {
                let fence = fence.as_u64();
                if fence.is_none() || (any && fence.is_none_or(|f| f < highest)) {
                    return Err("claim state is unreadable: malformed fence".into());
                }
            }
            None if any => return Err("claim state is unreadable: malformed fence".into()),
            None => {}
        }
        Ok(Grants {
            rows,
            now: crate::clock::now(),
        })
    }

    /// Run `change` over the grants under the book's lock; when it answers `true` beside its value, the book is replaced with what it left.
    pub fn change<T, E: From<String>>(
        &self,
        change: impl FnOnce(&mut Grants) -> Result<(T, bool), E>,
    ) -> Result<T, E> {
        let held = self.hold()?;
        let source = self.capture()?;
        let mut grants = Book::decode(source.as_ref().map(|(_, bytes)| bytes.as_slice()))?;
        let (value, write) = change(&mut grants)?;
        if write {
            let mut bytes = fleetd_infra::json::encode(&grants.rows)
                .map_err(|e| format!("claim state did not encode ({e})"))?;
            bytes.push(b'\n');
            replace_atomic_checked(&self.path, &bytes, ReplaceOptions { mode: 0o600 }, || {
                self.still_held(&held).map_err(io::Error::other)?;
                if self.capture().map_err(io::Error::other)? != source {
                    return Err(io::Error::other(format!(
                        "the custody book {} changed after this write read it; custody UNKNOWN",
                        self.path.display()
                    )));
                }
                Ok(())
            })
            .map_err(|e| {
                book_cache_remove(&self.path);
                match e {
                    ReplaceError::NotPublished(e) => format!("claim state was not written ({e})"),
                    e @ ReplaceError::PublishedButNotSynced(_) => {
                        format!("claim publication attempted; durability UNKNOWN ({e})")
                    }
                }
            })?;
            match regular_stamp(&self.path) {
                Some(stamp) => book_cache_put(self.path.clone(), stamp, Arc::new(grants.rows.clone()), true),
                None => book_cache_remove(&self.path),
            }
        }
        Ok(value)
    }
}

/// Maximum distinct `.claims.json` custody books held in `BOOK_CACHE`.
const BOOK_CACHE_MAX: usize = 16;

struct BookCacheEntry {
    stamp: FileStamp,
    rows: Arc<Map<String, Value>>,
    own_write: bool,
}

fleetd_infra::heap_size!(BookCacheEntry; rows);

type BookCache = Mutex<Vec<(PathBuf, BookCacheEntry)>>;
static BOOK_CACHE: OnceLock<BookCache> = OnceLock::new();

fn book_cache() -> &'static BookCache {
    BOOK_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| Some(vec![book_cache_census()]));
        Mutex::new(Vec::new())
    })
}

fn book_cache_census() -> fleetd_infra::heap::Reading {
    use fleetd_infra::heap::Reading;
    let r = Reading::new("tasks.custody.book_cache", "custody.rs:BOOK_CACHE", "BOOK_CACHE_MAX")
        .bound(BOOK_CACHE_MAX);
    let Some(held) = BOOK_CACHE.get() else {
        return r.entries(0).bytes(0);
    };
    r.read(held, |r, c| r.of(c.len(), c))
}

fn book_cache_put(path: PathBuf, stamp: FileStamp, rows: Arc<Map<String, Value>>, own_write: bool) {
    let mut held = book_cache().lock().unwrap_or_else(|e| e.into_inner());
    fleetd_infra::filecache::hold_newest(
        &mut held,
        BOOK_CACHE_MAX,
        (path, BookCacheEntry { stamp, rows, own_write }),
        |a, b| a.0 == b.0,
    );
}

fn book_cache_remove(path: &Path) {
    if let Some(cache) = BOOK_CACHE.get() {
        cache.lock().unwrap_or_else(|e| e.into_inner()).retain(|(p, _)| p != path);
    }
}

/// Combined on-disk identity of `custody.json` and its optional `custody.delta.jsonl` sidecar.
type CombinedStamp = (FileStamp, Option<FileStamp>);
/// Cached incremental base returned by `DocCache::incremental_base` when only the delta sidecar grew.
type IncrementalBase = (Arc<Value>, u64, usize, bool);

/// Nanoseconds per second for combining Unix metadata timestamp seconds and subseconds.
/// Maximum distinct custody store paths retained in `SUMMARY_CACHE`; past this bound the least recently used entry is evicted.
const SUMMARY_CACHE_MAX: usize = 16;
/// Maximum distinct custody store paths retained in `DOC_CACHE` (each holds the full parsed store document including `bodies`).
const DOC_CACHE_MAX: usize = 4;
/// Schema version for records appended to `custody.delta.jsonl`.
const DELTA_VERSION: u64 = 1;
/// Minimum base `custody.json` size (16 KiB) before `write_row` appends to `custody.delta.jsonl`
/// instead of rewriting the base file directly; tiny fixtures stay standalone while multi-hundred-KiB
/// stores stay O(change) per tracked mutation.
const DELTA_MIN_BASE_BYTES: u64 = 16 * 1024;
/// Compact `custody.delta.jsonl` back into `custody.json` (and prune finished row bodies) once the
/// sidecar reaches 256 KiB.
const DELTA_COMPACT_BYTES: u64 = 256 * 1024;
/// Compact `custody.delta.jsonl` back into `custody.json` once the sidecar reaches 256 records.
const DELTA_COMPACT_OPS: usize = 256;
/// Maximum allowed byte size when reading `custody.delta.jsonl` (64 MiB, matching `read_no_follow`).
const MAX_DELTA_READ_BYTES: u64 = 64 << 20;
/// Finished task-row statuses whose stored bodies can be pruned once unprotected by any active
/// lease, active override, or prepared force receipt.
const FINISHED_ROW_STATUSES: [&str; 4] = ["closed", "archived", "done", "cancelled"];
/// Live native states that must never be pruned even if a legacy status disagrees.
const ACTIVE_ROW_STATES: [&str; 3] = ["open", "active", "late"];

fn delta_path_for(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("custody.json");
    let delta_name = match name.strip_suffix(".json") {
        Some(stem) => format!("{stem}.delta.jsonl"),
        None => format!("{name}.delta.jsonl"),
    };
    path.with_file_name(delta_name)
}

fn is_combined_settled(stamp: CombinedStamp) -> bool {
    stamp.0.settled() && stamp.1.is_none_or(|s| s.settled())
}

fn regular_stamp(path: &Path) -> Option<FileStamp> {
    std::fs::symlink_metadata(path)
        .ok()
        .filter(std::fs::Metadata::is_file)
        .map(|m| FileStamp::from_meta(&m))
}

fn empty_store_doc() -> Value {
    let mut doc = Map::new();
    doc.insert("nouns".into(), Value::Object(Map::new()));
    doc.insert("leases".into(), Value::Object(Map::new()));
    Value::Object(doc)
}

/// Whether a folded task-row body represents a finished row eligible for body compaction.
pub(crate) fn is_finished_row_body(body: &Map<String, Value>) -> bool {
    let finished_status = body
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|s| FINISHED_ROW_STATUSES.contains(&s));
    if !finished_status {
        return false;
    }
    !body
        .get("state")
        .and_then(Value::as_str)
        .is_some_and(|s| ACTIVE_ROW_STATES.contains(&s))
}

/// Row ids that must keep their `bodies.row` entry because an active lease, active override, or
/// prepared force receipt currently references them.
pub(crate) fn protected_row_ids(doc: &Value) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    if let Some(leases) = doc.get("leases").and_then(Value::as_object) {
        out.extend(leases.keys().cloned());
    }
    if let Some(items) = doc
        .get("overrides")
        .and_then(|o| o.get("items"))
        .and_then(Value::as_object)
    {
        for rec in items.values() {
            if rec.get("active") == Some(&Value::Bool(true)) {
                if let Some(row_id) = rec.get("row_id").and_then(Value::as_str) {
                    out.insert(row_id.to_owned());
                }
            }
        }
    }
    if let Some(receipts) = doc.get("receipts").and_then(Value::as_object) {
        for rec in receipts.values() {
            if rec.get("state").and_then(Value::as_str) == Some("prepared") {
                if let Some(row_id) = rec
                    .get("payload")
                    .and_then(|p| p.get("row_id"))
                    .and_then(Value::as_str)
                {
                    out.insert(row_id.to_owned());
                }
            }
        }
    }
    out
}

/// Drop unprotected finished task-row entries from `doc["bodies"]["row"]` while preserving every
/// open/in-progress row, every protected row, `nouns`, `status`, `receipts`, `leases`, and `overrides`.
pub(crate) fn prune_finished_bodies(doc: &mut Value) -> usize {
    let protected = protected_row_ids(doc);
    let Some(rows) = doc
        .get_mut("bodies")
        .and_then(Value::as_object_mut)
        .and_then(|b| b.get_mut("row"))
        .and_then(Value::as_object_mut)
    else {
        return 0;
    };
    let before = rows.len();
    rows.retain(|row_id, body| {
        protected.contains(row_id) || !body.as_object().is_some_and(is_finished_row_body)
    });
    before.saturating_sub(rows.len())
}

/// One incremental mutation applied by `Store::write_row`, appended as one JSONL line to
/// `custody.delta.jsonl` so tracked writes stay O(change) instead of rewriting all of `custody.json`.
#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
struct RowDelta {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    row_revs: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    seat_revs: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    stale_seats: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    deactivated_overrides: Vec<String>,
}

impl RowDelta {
    fn is_empty(&self) -> bool {
        self.row_revs.is_empty()
            && self.seat_revs.is_empty()
            && self.stale_seats.is_empty()
            && self.deactivated_overrides.is_empty()
    }

    fn apply(&self, doc: &mut Value) {
        for (id, rev) in &self.row_revs {
            if let Some(slot) = doc
                .get_mut("nouns")
                .and_then(Value::as_object_mut)
                .and_then(|n| n.get_mut("row"))
                .and_then(Value::as_object_mut)
            {
                slot.insert(id.clone(), Value::from(*rev));
            }
        }
        for (seat, rev) in &self.seat_revs {
            if let Some(slot) = doc
                .get_mut("nouns")
                .and_then(Value::as_object_mut)
                .and_then(|n| n.get_mut("seat"))
                .and_then(Value::as_object_mut)
            {
                slot.insert(seat.clone(), Value::from(*rev));
            }
        }
        if !self.stale_seats.is_empty() {
            if let Some(seats) = doc
                .get_mut("status")
                .and_then(Value::as_object_mut)
                .and_then(|s| s.get_mut("seats"))
                .and_then(Value::as_object_mut)
            {
                for seat in &self.stale_seats {
                    if let Some(entry) = seats.get_mut(seat).and_then(Value::as_object_mut) {
                        entry.insert("current".into(), Value::Bool(false));
                    }
                }
            }
        }
        if !self.deactivated_overrides.is_empty() {
            if let Some(items) = doc
                .get_mut("overrides")
                .and_then(Value::as_object_mut)
                .and_then(|o| o.get_mut("items"))
                .and_then(Value::as_object_mut)
            {
                for oid in &self.deactivated_overrides {
                    if let Some(entry) = items.get_mut(oid).and_then(Value::as_object_mut) {
                        entry.insert("active".into(), Value::Bool(false));
                    }
                }
            }
        }
    }
}

#[derive(serde::Deserialize, serde::Serialize)]
struct DeltaLine {
    v: u64,
    base_dev: u64,
    base_ino: u64,
    base_size: u64,
    #[serde(flatten)]
    delta: RowDelta,
}

fn compute_row_delta(
    summary: &Value,
    body_owner: Option<&str>,
    row_id: &str,
    holder: Option<&str>,
    new_holder: Option<&str>,
) -> RowDelta {
    let mut delta = RowDelta::default();
    if let Some(rev) = summary["nouns"]
        .get("row")
        .and_then(|r| r.get(row_id))
        .and_then(Value::as_u64)
    {
        delta.row_revs.insert(row_id.to_owned(), rev.saturating_add(1));
    }
    if let Some(h) = holder {
        if let Some(rev) = summary["nouns"]
            .get("seat")
            .and_then(|s| s.get(h))
            .and_then(Value::as_u64)
        {
            delta.seat_revs.insert(h.to_owned(), rev.saturating_add(1));
        }
    }
    if let Some(owner) = new_holder {
        if let Some(seats) = summary.get("status").and_then(|s| s.get("seats")) {
            for seat in [body_owner, Some(owner)].into_iter().flatten() {
                if seats.get(seat).is_some_and(Value::is_object)
                    && !delta.stale_seats.iter().any(|s| s == seat)
                {
                    delta.stale_seats.push(seat.to_owned());
                }
            }
        }
        if let Some(items) = summary
            .get("overrides")
            .and_then(|o| o.get("items"))
            .and_then(Value::as_object)
        {
            for (oid, r) in items {
                if r["row_id"] == row_id
                    && r["active"] == Value::Bool(true)
                    && r["new_holder"]
                        .as_str()
                        .is_some_and(|h| h.to_lowercase() != owner.to_lowercase())
                {
                    delta.deactivated_overrides.push(oid.clone());
                }
            }
        }
    }
    delta
}

enum TailRead {
    Absent,
    Shrank,
    Bytes(Vec<u8>),
}

/// Project a validated store document into its compact metadata summary by omitting the large
/// `bodies` table (~19 MiB on the hub), which read-only custody queries never inspect.
fn strip_bodies(doc: &Value) -> Arc<Value> {
    let mut out = Map::new();
    if let Some(map) = doc.as_object() {
        for (k, v) in map {
            if k != "bodies" {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    Arc::new(Value::Object(out))
}

struct DocCacheEntry {
    stamp: CombinedStamp,
    doc: Arc<Value>,
    /// True when this process published the base or appended the delta under the store lock and
    /// recorded the post-write stat before releasing it; such entries may hit before the racy window.
    own_write: bool,
    delta_offset: u64,
    delta_ops: usize,
    tick: u64,
}

fleetd_infra::heap_size!(DocCacheEntry; doc);

#[derive(Default)]
struct DocCache {
    tick: u64,
    entries: BTreeMap<PathBuf, DocCacheEntry>,
}

impl DocCache {
    fn get(&mut self, path: &Path, stamp: CombinedStamp) -> Option<(Arc<Value>, usize)> {
        let hit = self
            .entries
            .get(path)
            .filter(|e| e.stamp == stamp && (e.own_write || is_combined_settled(stamp)))
            .map(|e| (Arc::clone(&e.doc), e.delta_ops))?;
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if let Some(entry) = self.entries.get_mut(path) {
            entry.tick = tick;
        }
        Some(hit)
    }

    fn incremental_base(
        &self,
        path: &Path,
        base_stamp: FileStamp,
        delta_stamp: Option<FileStamp>,
    ) -> Option<IncrementalBase> {
        let ds = delta_stamp?;
        let entry = self.entries.get(path)?;
        if entry.stamp.0 != base_stamp || !(entry.own_write || base_stamp.settled()) {
            return None;
        }
        let same_stream = match entry.stamp.1 {
            None => entry.delta_offset == 0,
            Some(prev_ds) => prev_ds.dev == ds.dev && prev_ds.ino == ds.ino && ds.len >= entry.delta_offset,
        };
        if !same_stream {
            return None;
        }
        Some((
            Arc::clone(&entry.doc),
            entry.delta_offset,
            entry.delta_ops,
            entry.own_write,
        ))
    }

    fn insert(
        &mut self,
        path: PathBuf,
        stamp: CombinedStamp,
        doc: Arc<Value>,
        own_write: bool,
        delta_offset: u64,
        delta_ops: usize,
    ) {
        if !self.entries.contains_key(&path) {
            while self.entries.len() >= DOC_CACHE_MAX {
                let Some(oldest) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, e)| e.tick)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                self.entries.remove(&oldest);
            }
        }
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        self.entries.insert(
            path,
            DocCacheEntry {
                stamp,
                doc,
                own_write,
                delta_offset,
                delta_ops,
                tick,
            },
        );
    }

    fn apply_own_delta(
        &mut self,
        path: &Path,
        prev_stamp: CombinedStamp,
        next_stamp: CombinedStamp,
        delta: &RowDelta,
        delta_offset: u64,
    ) {
        let Some(entry) = self.entries.get_mut(path) else {
            return;
        };
        if entry.stamp != prev_stamp {
            self.entries.remove(path);
            return;
        }
        delta.apply(Arc::make_mut(&mut entry.doc));
        self.tick = self.tick.wrapping_add(1);
        entry.stamp = next_stamp;
        entry.own_write = true;
        entry.delta_offset = delta_offset;
        entry.delta_ops = entry.delta_ops.saturating_add(1);
        entry.tick = self.tick;
    }

    fn remove(&mut self, path: &Path) {
        self.entries.remove(path);
    }
}

struct SummaryCacheEntry {
    stamp: CombinedStamp,
    summary: Arc<Value>,
    delta_ops: usize,
    tick: u64,
}

fleetd_infra::heap_size!(SummaryCacheEntry; summary);

#[derive(Default)]
struct SummaryCache {
    tick: u64,
    entries: BTreeMap<PathBuf, SummaryCacheEntry>,
}

impl SummaryCache {
    fn get(&mut self, path: &Path, stamp: CombinedStamp) -> Option<Arc<Value>> {
        let hit = self
            .entries
            .get(path)
            .filter(|e| e.stamp == stamp)
            .map(|e| Arc::clone(&e.summary))?;
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if let Some(entry) = self.entries.get_mut(path) {
            entry.tick = tick;
        }
        Some(hit)
    }

    fn delta_ops(&self, path: &Path, stamp: CombinedStamp) -> Option<usize> {
        self.entries
            .get(path)
            .filter(|e| e.stamp == stamp)
            .map(|e| e.delta_ops)
    }

    fn insert(
        &mut self,
        path: PathBuf,
        stamp: CombinedStamp,
        summary: Arc<Value>,
        delta_ops: usize,
    ) {
        if !self.entries.contains_key(&path) {
            while self.entries.len() >= SUMMARY_CACHE_MAX {
                let Some(oldest) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, e)| e.tick)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                self.entries.remove(&oldest);
            }
        }
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        self.entries.insert(
            path,
            SummaryCacheEntry {
                stamp,
                summary,
                delta_ops,
                tick,
            },
        );
    }

    fn apply_own_delta(
        &mut self,
        path: &Path,
        prev_stamp: CombinedStamp,
        next_stamp: CombinedStamp,
        delta: &RowDelta,
    ) {
        let Some(entry) = self.entries.get_mut(path) else {
            return;
        };
        if entry.stamp != prev_stamp {
            self.entries.remove(path);
            return;
        }
        delta.apply(Arc::make_mut(&mut entry.summary));
        self.tick = self.tick.wrapping_add(1);
        entry.stamp = next_stamp;
        entry.delta_ops = entry.delta_ops.saturating_add(1);
        entry.tick = self.tick;
    }

    fn remove(&mut self, path: &Path) {
        self.entries.remove(path);
    }
}

/// Process-wide stat-keyed full custody document cache shared across `Store::open` instances so
/// repeated resident writes (`write_row` / `change`) and `doc()` calls against an unchanged store
/// read 0 bytes from disk while invalidating immediately on any external replacement or modification.
static DOC_CACHE: OnceLock<Mutex<DocCache>> = OnceLock::new();

/// Process-wide stat-keyed metadata summary cache (omits `bodies`) shared across `Store::open` instances so repeated
/// `task_write` / `Record::publish` / read-only custody calls against an unchanged multi-MiB store read 0 bytes from disk.
static SUMMARY_CACHE: OnceLock<Mutex<SummaryCache>> = OnceLock::new();

fn doc_cache() -> &'static Mutex<DocCache> {
    DOC_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| Some(vec![doc_cache_census()]));
        Mutex::new(DocCache::default())
    })
}

fn summary_cache() -> &'static Mutex<SummaryCache> {
    SUMMARY_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| Some(vec![summary_cache_census()]));
        Mutex::new(SummaryCache::default())
    })
}

fn doc_cache_census() -> fleetd_infra::heap::Reading {
    use fleetd_infra::heap::Reading;
    let r = Reading::new("tasks.custody.doc_cache", "custody.rs:DOC_CACHE", "DOC_CACHE_MAX")
        .bound(DOC_CACHE_MAX);
    let Some(held) = DOC_CACHE.get() else {
        return r.entries(0).bytes(0);
    };
    r.read(held, |r, c| r.of(c.entries.len(), &c.entries))
}

fn summary_cache_census() -> fleetd_infra::heap::Reading {
    use fleetd_infra::heap::Reading;
    let r = Reading::new(
        "tasks.custody.summary_cache",
        "custody.rs:SUMMARY_CACHE",
        "SUMMARY_CACHE_MAX",
    )
    .bound(SUMMARY_CACHE_MAX);
    let Some(held) = SUMMARY_CACHE.get() else {
        return r.entries(0).bytes(0);
    };
    r.read(held, |r, c| r.of(c.entries.len(), &c.entries))
}

pub struct Store {
    path: PathBuf,
    delta: PathBuf,
    lock: PathBuf,
    wait: Duration,
    poll: Duration,
}

impl Store {
    pub fn open(root: &Path, settings: &Settings) -> Store {
        let path = root.join(&settings.custody_store_file);
        let delta = delta_path_for(&path);
        Store {
            path,
            delta,
            lock: root.join(format!("{}.lock", settings.custody_store_file)),
            wait: settings.ledger.lock_wait,
            poll: settings.ledger.lock_poll,
        }
    }

    fn clear_caches(&self) {
        doc_cache().lock().unwrap_or_else(|e| e.into_inner()).remove(&self.path);
        summary_cache().lock().unwrap_or_else(|e| e.into_inner()).remove(&self.path);
    }

    fn delta_stamp_checked(&self) -> Result<Option<FileStamp>, String> {
        match std::fs::symlink_metadata(&self.delta) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Ok(meta) if meta.is_file() => Ok(Some(FileStamp::from_meta(&meta))),
            Ok(_) => Err(format!(
                "the custody delta {} is unreadable: not a regular file",
                self.delta.display()
            )),
            Err(e) => Err(format!(
                "the custody delta {} is unreadable: {e}",
                self.delta.display()
            )),
        }
    }

    fn combined_stamp_opt(&self) -> Option<CombinedStamp> {
        let base = regular_stamp(&self.path)?;
        let delta = self.delta_stamp_checked().ok()?;
        Some((base, delta))
    }

    fn cached_delta_ops(&self, stamp: CombinedStamp) -> Option<usize> {
        if let Some(ops) = summary_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .delta_ops(&self.path, stamp)
        {
            return Some(ops);
        }
        doc_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .get(&self.path)
            .filter(|e| e.stamp == stamp)
            .map(|e| e.delta_ops)
    }

    /// Record the post-rename stat of a full base document this process just published under
    /// `self.lock` into both `DOC_CACHE` (marked `own_write = true`) and `SUMMARY_CACHE`.
    fn cache_after_write(&self, doc: &Arc<Value>) {
        match self.combined_stamp_opt() {
            Some(stamp) if stamp.1.is_none() => {
                let summary = strip_bodies(doc);
                doc_cache()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(self.path.clone(), stamp, Arc::clone(doc), true, 0, 0);
                summary_cache()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(self.path.clone(), stamp, summary, 0);
            }
            _ => self.clear_caches(),
        }
    }

    /// Encode and atomically replace `custody.json` under the held lock, removing any folded
    /// `custody.delta.jsonl` sidecar and updating both caches on success or clearing them on failure.
    fn write_locked(&self, doc: Value) -> Result<Arc<Value>, String> {
        let mut bytes = fleetd_infra::json::encode(&doc).map_err(|e| e.to_string())?;
        bytes.push(b'\n');
        if let Err(e) = replace_atomic(&self.path, &bytes, ReplaceOptions { mode: 0o600 }) {
            self.clear_caches();
            return Err(e.to_string());
        }
        match std::fs::remove_file(&self.delta) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                self.clear_caches();
                return Err(format!("custody delta cleanup failed ({e})"));
            }
        }
        let next = Arc::new(doc);
        self.cache_after_write(&next);
        Ok(next)
    }

    /// If `custody.delta.jsonl` contains lines bound to a prior base snapshot (e.g. from an
    /// interrupted compaction), unlink the stale sidecar before appending a new delta for `base`.
    fn drop_stale_delta_locked(&self, base: FileStamp) -> Result<bool, String> {
        let bytes = match self.read_delta_tail(0)? {
            TailRead::Absent | TailRead::Shrank => return Ok(false),
            TailRead::Bytes(b) => b,
        };
        let Some(first_line) = bytes.split_inclusive(|&b| b == b'\n').next() else {
            return Ok(false);
        };
        if !first_line.ends_with(b"\n") {
            return Ok(false);
        }
        let Ok(raw) = fleetd_infra::json::decode_strict(first_line) else {
            return Ok(false);
        };
        let Ok(rec) = serde_json::from_value::<DeltaLine>(raw) else {
            return Ok(false);
        };
        if rec.v == DELTA_VERSION
            && rec.base_dev == base.dev
            && rec.base_ino == base.ino
            && rec.base_size == base.len
        {
            return Ok(false);
        }
        match std::fs::remove_file(&self.delta) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
            Err(e) => Err(format!(
                "stale custody delta {} could not be removed ({e})",
                self.delta.display()
            )),
        }
    }

    /// Append one O(change) delta record to `custody.delta.jsonl` under `self.lock` and fold it
    /// into `SUMMARY_CACHE`, `DOC_CACHE`, and any open pass in place without cloning `bodies`.
    fn append_delta_locked(
        &self,
        base: FileStamp,
        prev_delta: Option<FileStamp>,
        delta: &RowDelta,
    ) -> Result<(), String> {
        let prev_stamp = (base, prev_delta);
        if prev_delta.is_some() && self.cached_delta_ops(prev_stamp).is_none() {
            let _ = self.drop_stale_delta_locked(base)?;
        }
        let line_rec = DeltaLine {
            v: DELTA_VERSION,
            base_dev: base.dev,
            base_ino: base.ino,
            base_size: base.len,
            delta: delta.clone(),
        };
        let mut bytes = fleetd_infra::json::encode(&line_rec).map_err(|e| e.to_string())?;
        bytes.push(b'\n');
        let mut opts = OpenOptions::new();
        opts.create(true).append(true).mode(0o600);
        let mut file = open_no_follow(&self.delta, &mut opts, true).map_err(|e| {
            self.clear_caches();
            format!("custody delta {} did not open ({e})", self.delta.display())
        })?;
        if let Err(e) = file.write_all(&bytes).and_then(|()| file.sync_data()) {
            self.clear_caches();
            return Err(format!("custody delta {} write failed ({e})", self.delta.display()));
        }
        drop(file);
        let next_delta = self.delta_stamp_checked().inspect_err(|_| self.clear_caches())?;
        let next_stamp = (base, next_delta);
        let next_offset = next_delta.map_or(0, |s| s.len);
        summary_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .apply_own_delta(&self.path, prev_stamp, next_stamp, delta);
        doc_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .apply_own_delta(&self.path, prev_stamp, next_stamp, delta, next_offset);
        in_pass(&self.path, |p| {
            if let Some(doc) = p.doc.as_mut() {
                delta.apply(Arc::make_mut(doc));
            }
        });
        Ok(())
    }

    fn read_delta_tail(&self, offset: u64) -> Result<TailRead, String> {
        let unread = |why: &str| format!("the custody delta {} is unreadable: {why}", self.delta.display());
        let mut opts = OpenOptions::new();
        opts.read(true);
        let mut file = match open_no_follow(&self.delta, &mut opts, true) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(TailRead::Absent),
            Err(e) => return Err(unread(&e.to_string())),
        };
        let meta = file.metadata().map_err(|e| unread(&e.to_string()))?;
        if !meta.is_file() {
            return Err(unread("not a regular file"));
        }
        let len = meta.len();
        if len > MAX_DELTA_READ_BYTES {
            return Err(unread("exceeds size cap"));
        }
        if offset > len {
            return Ok(TailRead::Shrank);
        }
        if offset > 0 {
            file.seek(SeekFrom::Start(offset))
                .map_err(|e| unread(&e.to_string()))?;
        }
        let cap = MAX_DELTA_READ_BYTES.saturating_sub(offset);
        let mut bytes = Vec::new();
        file.take(cap.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|e| unread(&e.to_string()))?;
        if bytes.len() as u64 > cap {
            return Err(unread("exceeds size cap"));
        }
        Ok(TailRead::Bytes(bytes))
    }

    fn replay_delta_bytes(
        &self,
        doc: &mut Value,
        base: FileStamp,
        bytes: &[u8],
    ) -> Result<(usize, u64), String> {
        let unread = |why: &str| format!("the custody delta {} is unreadable: {why}", self.delta.display());
        let mut ops = 0usize;
        let mut consumed = 0u64;
        for line in bytes.split_inclusive(|&b| b == b'\n') {
            if !line.ends_with(b"\n") {
                // Incomplete/torn trailing line without newline: stop replay safely before it.
                break;
            }
            consumed = consumed.saturating_add(line.len() as u64);
            let trimmed = line.trim_ascii();
            if trimmed.is_empty() {
                continue;
            }
            let raw = fleetd_infra::json::decode_strict(trimmed)
                .map_err(|e| unread(&e.to_string()))?;
            let rec: DeltaLine = serde_json::from_value(raw)
                .map_err(|e| unread(&e.to_string()))?;
            if rec.v != DELTA_VERSION {
                return Err(unread("unsupported delta version"));
            }
            if rec.base_dev != base.dev || rec.base_ino != base.ino || rec.base_size != base.len {
                // Stale line left from a prior base snapshot before compaction cleanup.
                continue;
            }
            rec.delta.apply(doc);
            ops = ops.saturating_add(1);
        }
        Ok((ops, consumed))
    }

    pub fn task_write<T>(
        &self,
        row_id: &str,
        seat: &str,
        verb: &str,
        write: impl FnOnce() -> Result<(T, bool), String>,
    ) -> Result<T, String> {
        self.write_row(row_id, seat, verb, (verb == "claim").then_some(seat), write)
    }

    pub(crate) fn task_handoff<T>(
        &self, row_id: &str, seat: &str, to: &str, write: impl FnOnce() -> Result<(T, bool), String>,
    ) -> Result<T, String> {
        self.write_row(row_id, seat, "handoff", Some(to), write)
    }

    fn write_row<T>(
        &self, row_id: &str, seat: &str, verb: &str, new_holder: Option<&str>,
        write: impl FnOnce() -> Result<(T, bool), String>,
    ) -> Result<T, String> {
        let _held = LockGuard::exclusive_until(&self.lock, lock_deadline(self.wait), self.poll)
            .map_err(|e| format!("the custody store's lock was not had ({e}); nothing was written"))?;
        let summary = self.doc_summary().map_err(|e| format!("{e}; nothing was written"))?;
        // Keep the exact before/after witness intact between durable preparation and settlement, even after a crash.
        if crate::actuator::prepared_on(&summary, row_id)?.is_some() {
            return Err(format!("{row_id}: UNKNOWN: a prepared force needs recovery before another write"));
        }
        // A seat an override force-moved off the row writes nothing more on it until the row moves again or the
        // override is undone.
        check_fence(&summary, row_id, seat)?;
        let holder = summary["leases"].get(row_id).and_then(|l| l["seat"].as_str()).map(str::to_owned);
        if let Some(holder) = holder.as_deref().filter(|h| verb == "claim" && *h != seat) {
            return Err(format!("row already has active custody with {holder} (--force --reason TEXT takes it)"));
        }
        let would_move = new_holder.is_some()
            || summary["nouns"].get("row").and_then(|r| r.get(row_id)).is_some()
            || holder.as_deref().is_some_and(|h| summary["nouns"].get("seat").and_then(|s| s.get(h)).is_some());
        let (value, wrote) = write()?;
        if !wrote || !would_move {
            return Ok(value);
        }
        let move_err = |e: String| {
            format!(
                "{} was written, but its custody revision did not move ({e}); a custody reading taken before it may still act",
                repr(row_id)
            )
        };
        if let Some(base) = regular_stamp(&self.path).filter(|s| s.len >= DELTA_MIN_BASE_BYTES) {
            let prev_delta = self.delta_stamp_checked().map_err(&move_err)?;
            let body_owner = match new_holder {
                Some(_) => {
                    let full = self.read().map_err(&move_err)?;
                    full["bodies"]["row"][row_id]["owner"].as_str().map(str::to_owned)
                }
                None => None,
            };
            let delta = compute_row_delta(
                &summary,
                body_owner.as_deref(),
                row_id,
                holder.as_deref(),
                new_holder,
            );
            if delta.is_empty() {
                return Ok(value);
            }
            let prev_size = prev_delta.map_or(0, |s| s.len);
            let prev_ops = self.cached_delta_ops((base, prev_delta)).unwrap_or(0);
            if prev_size >= DELTA_COMPACT_BYTES
                || prev_ops.saturating_add(1) >= DELTA_COMPACT_OPS
            {
                let mut doc = (*self.read().map_err(&move_err)?).clone();
                delta.apply(&mut doc);
                prune_finished_bodies(&mut doc);
                self.write_locked(doc).map_err(&move_err)?;
            } else {
                self.append_delta_locked(base, prev_delta, &delta)
                    .map_err(&move_err)?;
            }
            return Ok(value);
        }
        let mut doc = (*self.read().map_err(|e| format!("{e}; nothing was written"))?).clone();
        let mut moved = bump(&mut doc, "row", row_id);
        if let Some(holder) = &holder {
            moved |= bump(&mut doc, "seat", holder);
        }
        if let Some(owner) = new_holder {
            moved |= crate::actuator::Actuator::moved_in(&mut doc, row_id, owner);
        }
        if moved {
            self.write_locked(doc).map_err(&move_err)?;
        }
        Ok(value)
    }

    /// The store document as one unlocked read sees it — no lock, no write; for callers that need `bodies`. Inside a
    /// pass ([`pass_scope`]) this is the pass's one document, refreshed by every change the pass makes under the lock.
    pub(crate) fn doc(&self) -> Result<Arc<Value>, String> {
        if let Some(Some(hit)) = in_pass(&self.path, |p| p.doc.clone()) {
            return Ok(hit);
        }
        let got = self.read();
        if let Ok(doc) = &got {
            in_pass(&self.path, |p| p.doc = Some(Arc::clone(doc)));
        }
        got
    }

    /// The store's file, for the pass scope keyed on it.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Unlocked stat-keyed metadata summary of the store document (omits `bodies`, ~99% of the hub
    /// file): serves fingerprints, pending-effect scans, digests, lease lookups, `Record::publish`
    /// fences, and propose-mode replays with zero disk reads when the regular file's identity and
    /// delta sidecar have not moved, while failing closed on symlinks, unreadable files, or corrupt JSON.
    pub(crate) fn doc_summary(&self) -> Result<Arc<Value>, String> {
        match std::fs::symlink_metadata(&self.path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.clear_caches();
                Ok(Arc::new(empty_store_doc()))
            }
            Ok(meta) if meta.is_file() => {
                let base_stamp = FileStamp::from_meta(&meta);
                let delta_stamp = match self.delta_stamp_checked() {
                    Ok(d) => d,
                    Err(e) => {
                        self.clear_caches();
                        return Err(e);
                    }
                };
                let combined: CombinedStamp = (base_stamp, delta_stamp);
                if let Some(hit) = summary_cache()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&self.path, combined)
                {
                    return Ok(hit);
                }
                let (doc, delta_ops) = self.read_with_ops()?;
                let summary = strip_bodies(&doc);
                let after = self.combined_stamp_opt();
                let mut held = summary_cache().lock().unwrap_or_else(|e| e.into_inner());
                if after == Some(combined) {
                    held.insert(self.path.clone(), combined, Arc::clone(&summary), delta_ops);
                } else {
                    held.remove(&self.path);
                }
                Ok(summary)
            }
            _ => {
                self.clear_caches();
                self.read_from_disk().map(|doc| strip_bodies(&doc))
            }
        }
    }

    /// Run `change` over the whole store document under the store's lock; when it answers `true` beside its value, the document is replaced with what it left.
    pub(crate) fn change<T, E: From<String>>(
        &self,
        change: impl FnOnce(&mut Value) -> Result<(T, bool), E>,
    ) -> Result<T, E> {
        let _held = LockGuard::exclusive_until(&self.lock, lock_deadline(self.wait), self.poll)
            .map_err(|e| format!("the custody store's lock was not had ({e}); nothing was written"))?;
        let base = self.read().map_err(|e| format!("{e}; nothing was written"))?;
        let mut doc = (*base).clone();
        let (value, write) = match change(&mut doc) {
            Ok(got) => got,
            Err(e) => {
                in_pass(&self.path, |p| p.doc = None);
                return Err(e);
            }
        };
        let next = if write {
            match self.write_locked(doc) {
                Ok(published) => published,
                Err(e) => {
                    in_pass(&self.path, |p| p.doc = None);
                    return Err(E::from(format!(
                        "{} was written inside the act, but its publication failed ({e})",
                        self.path.display()
                    )));
                }
            }
        } else {
            base
        };
        // The pass's next read answers what this change left under the lock: the published document, or the one it
        // read when it answered that nothing needed writing.
        in_pass(&self.path, |p| p.doc = Some(next));
        Ok(value)
    }

    /// Stat-keyed full custody document read backed by `DOC_CACHE` and incremental `custody.delta.jsonl`
    /// tail replay: serves unchanged resident writes and settled external files with 0 disk bytes
    /// read, replays only appended delta tail bytes when the base snapshot is unchanged, and fails
    /// closed on symlinks, unreadable files, or corrupt JSON.
    fn read(&self) -> Result<Arc<Value>, String> {
        self.read_with_ops().map(|(doc, _)| doc)
    }

    fn read_with_ops(&self) -> Result<(Arc<Value>, usize), String> {
        match std::fs::symlink_metadata(&self.path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.clear_caches();
                Ok((Arc::new(empty_store_doc()), 0))
            }
            Ok(meta) if meta.is_file() => {
                let base_stamp = FileStamp::from_meta(&meta);
                let delta_stamp = match self.delta_stamp_checked() {
                    Ok(d) => d,
                    Err(e) => {
                        self.clear_caches();
                        return Err(e);
                    }
                };
                let combined: CombinedStamp = (base_stamp, delta_stamp);
                let incremental = {
                    let mut held = doc_cache().lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(hit) = held.get(&self.path, combined) {
                        return Ok(hit);
                    }
                    held.incremental_base(&self.path, base_stamp, delta_stamp)
                };
                if let Some((cached_doc, prev_offset, prev_ops, base_own)) = incremental {
                    if let TailRead::Bytes(tail) = self.read_delta_tail(prev_offset)? {
                        let mut doc = (*cached_doc).clone();
                        let (new_ops, consumed) = self.replay_delta_bytes(&mut doc, base_stamp, &tail)?;
                        let next_offset = prev_offset.saturating_add(consumed);
                        let next_ops = prev_ops.saturating_add(new_ops);
                        let doc = Arc::new(doc);
                        let after = self.combined_stamp_opt();
                        let delta_settled = delta_stamp.is_none_or(|s| s.settled());
                        let cacheable = after == Some(combined)
                            && (is_combined_settled(combined) || (base_own && delta_settled));
                        let mut held = doc_cache().lock().unwrap_or_else(|e| e.into_inner());
                        if cacheable {
                            held.insert(
                                self.path.clone(),
                                combined,
                                Arc::clone(&doc),
                                false,
                                next_offset,
                                next_ops,
                            );
                        }
                        return Ok((doc, next_ops));
                    }
                }
                let mut doc = self.read_from_disk()?;
                let (ops, consumed) = match delta_stamp {
                    Some(_) => match self.read_delta_tail(0)? {
                        TailRead::Absent | TailRead::Shrank => (0, 0),
                        TailRead::Bytes(bytes) => self.replay_delta_bytes(&mut doc, base_stamp, &bytes)?,
                    },
                    None => (0, 0),
                };
                let doc = Arc::new(doc);
                let after = self.combined_stamp_opt();
                let mut held = doc_cache().lock().unwrap_or_else(|e| e.into_inner());
                if after == Some(combined) && is_combined_settled(combined) {
                    held.insert(
                        self.path.clone(),
                        combined,
                        Arc::clone(&doc),
                        false,
                        consumed,
                        ops,
                    );
                } else {
                    held.remove(&self.path);
                }
                Ok((doc, ops))
            }
            _ => {
                self.clear_caches();
                self.read_from_disk().map(|doc| (Arc::new(doc), 0))
            }
        }
    }

    /// The store as one object with its two tables, read directly from disk without following
    /// symlinks. An absent store is an empty one; one that does not read, or whose revisions are
    /// not counts or whose leases name no seat, is UNKNOWN.
    fn read_from_disk(&self) -> Result<Value, String> {
        #[cfg(test)]
        STORE_READS.with(|n| n.set(n.get() + 1));
        let unread = |why: &str| format!("the custody store {} is unreadable: {why}", self.path.display());
        let mut doc = match read_no_follow(&self.path) {
            Ok(bytes) => match fleetd_infra::json::decode_strict(&bytes).map_err(|e| unread(&e.to_string()))? {
                Value::Object(doc) => doc,
                _ => return Err(unread("expected an object")),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
            Err(e) => return Err(unread(&e.to_string())),
        };
        let nouns = doc.entry("nouns").or_insert_with(|| Value::Object(Map::new()));
        let kinds = nouns.as_object().ok_or_else(|| unread("nouns is not an object"))?;
        let counted = |revs: &Value| revs.as_object().is_some_and(|m| m.values().all(Value::is_u64));
        if !kinds.values().all(counted) {
            return Err(unread("a noun's revision is not a count"));
        }
        let leases = doc.entry("leases").or_insert_with(|| Value::Object(Map::new()));
        let named = |l: &Value| l["seat"].as_str().is_some_and(|s| !s.is_empty());
        if !leases.as_object().is_some_and(|m| m.values().all(named)) {
            return Err(unread("a lease names no seat"));
        }
        Ok(Value::Object(doc))
    }
}

/// What one pass keeps: the store document as the pass last saw it (under its lock whenever it changed), and the
/// live settings it loaded, so a pass takes each once and the next pass sees whatever changed.
#[derive(Default)]
pub(crate) struct Pass {
    pub(crate) doc: Option<Arc<Value>>,
    pub(crate) settings: Option<Settings>,
}

thread_local! {
    /// The open pass, keyed by its store's path: one thread runs one pass at a time, and a scope nested on the same
    /// store joins the outer one rather than taking the document again.
    static PASS: std::cell::RefCell<Option<(PathBuf, Pass)>> = const { std::cell::RefCell::new(None) };
}

/// Run `f` as one pass over `store`: every read of that store inside takes the document once (each change refreshes
/// it under the lock), and a settings load through [`Pass::settings`] is taken once. A pass nested on the same store
/// joins the outer one.
pub(crate) fn pass_scope<T>(store: &Path, f: impl FnOnce() -> T) -> T {
    if in_pass(store, |_| ()).is_some() {
        return f();
    }
    PASS.with(|p| *p.borrow_mut() = Some((store.to_path_buf(), Pass::default())));
    struct Leave;
    impl Drop for Leave {
        fn drop(&mut self) {
            PASS.with(|p| *p.borrow_mut() = None);
        }
    }
    let _leave = Leave;
    f()
}

/// `f` over the open pass when it is `store`'s.
pub(crate) fn in_pass<T>(store: &Path, f: impl FnOnce(&mut Pass) -> T) -> Option<T> {
    PASS.with(|p| match p.borrow_mut().as_mut() {
        Some((path, pass)) if path.as_path() == store => Some(f(pass)),
        _ => None,
    })
}

impl Pass {
    /// The live settings, loaded once per pass.
    pub(crate) fn settings(&mut self, root: &Path) -> Result<Settings, String> {
        match &self.settings {
            Some(s) => Ok(s.clone()),
            None => {
                let s = Settings::load(root)?;
                self.settings = Some(s.clone());
                Ok(s)
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    /// How many times this thread took the custody store document. A thread-local, not a static: the crate's tests
    /// run many to a process, each on its own thread, so a count read here is only ever the caller's own reads.
    static STORE_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many times this thread has read the custody store document, for a test's read-count tooth. Compiled only for
/// test builds, and crate-private on purpose: the teeth that read it are the crate's own unit tests (`cfg(test)`), so
/// no integration binary may import it and no `pub` root has to reach it.
#[cfg(test)]
pub(crate) fn store_reads() -> u64 {
    STORE_READS.with(std::cell::Cell::get)
}

pub(crate) fn check_fence(doc: &Value, row_id: &str, seat: &str) -> Result<(), String> {
    if let Some(fence) = crate::actuator::fenced_seat(doc, row_id, seat) {
        return Err(format!(
            "{seat} is fenced off {row_id}: {} moved it to {} ({}); undo: {}",
            fence["by"].as_str().unwrap_or(""),
            fence["new_holder"].as_str().unwrap_or(""),
            fence["reason"].as_str().unwrap_or(""),
            fence["undo"].as_str().unwrap_or("")
        ));
    }
    Ok(())
}

/// Compute a lock deadline without panicking on `Duration::MAX`.
fn lock_deadline(wait: Duration) -> Instant {
    Instant::now()
        .checked_add(wait)
        .unwrap_or_else(|| Instant::now() + Duration::from_secs(3600))
}

/// A whole regular file, opened through fleetd-infra without following a symlink: a link, FIFO or other non-file is an
/// error the caller refuses, never an empty read. NotFound stays NotFound, so the caller's absent-file answer is unchanged.
pub(crate) fn read_no_follow(path: &Path) -> std::io::Result<Vec<u8>> {
    const MAX_READ_BYTES: u64 = 64 << 20;
    fleetd_infra::fs::read_no_follow(path, MAX_READ_BYTES, false).map(|(bytes, _)| bytes)
}

fn bump(doc: &mut Value, kind: &str, id: &str) -> bool {
    match doc["nouns"].get_mut(kind).and_then(|revs| revs.get_mut(id)) {
        Some(rev) => {
            *rev = Value::from(rev.as_u64().unwrap_or(0).saturating_add(1));
            true
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("fleetd-custody-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(dir.join("chat")).unwrap();
        dir
    }

    fn book_at(root: &Path, values: Value) -> Book {
        let settings = Settings::from_values(values.as_object().unwrap()).unwrap();
        Book::open(root, &settings)
    }

    const SEEDED: &[u8] = b"{\"_fence\": 1, \"path:proj:a\": {\"holder\": \"carol\", \"session\": null, \"lease\": \"0123456789abcdef\", \"fence\": 1, \"exp_mono\": 1e12, \"exp_wall\": 4e9, \"ts\": \"t\"}}\n";

    /// A write that adds one grant, stamped through `stamp`.
    fn add(g: &mut Grants, stamp: impl FnOnce(&mut Grant, f64) -> Result<(), String>) -> Result<((), bool), String> {
        let mut grant = Grant::new();
        for (k, v) in [("holder", "dave"), ("lease", "fedcba9876543210"), ("ts", "t")] {
            grant.insert(k.into(), v.into());
        }
        grant.insert("fence".into(), g.next_fence().into());
        stamp(&mut grant, g.now)?;
        g.rows.insert("path:proj:b".into(), Value::Object(grant));
        Ok(((), true))
    }

    #[test]
    fn a_book_changed_between_read_and_publish_is_never_overwritten() {
        for replaced in [true, false] {
            let root = scratch("swap");
            let path = root.join("chat/.claims.json");
            std::fs::write(&path, SEEDED).unwrap();
            let book = book_at(&root, serde_json::json!({}));
            let other = b"{\"_fence\": 7}\n";
            let got = book.change(|g| {
                if replaced {
                    std::fs::write(root.join("chat/other"), other).unwrap();
                    std::fs::rename(root.join("chat/other"), &path).unwrap();
                } else {
                    std::fs::write(&path, other).unwrap();
                }
                add(g, |grant, now| set_end_with(grant, now, 60, Some(1.0)))
            });
            let why = got.expect_err("a changed book was published over");
            assert!(why.contains("UNKNOWN"), "{why}");
            assert_eq!(std::fs::read(&path).unwrap(), other, "replaced={replaced}");
        }
    }

    #[test]
    fn a_lock_pair_split_before_publish_is_never_written_through() {
        let root = scratch("split");
        let path = root.join("chat/.claims.json");
        std::fs::write(&path, SEEDED).unwrap();
        let book = book_at(&root, serde_json::json!({}));
        let got = book.change(|g| {
            let alias = root.join("chat/.claims.json.lock");
            std::fs::remove_file(&alias).unwrap();
            std::fs::write(&alias, b"").unwrap();
            add(g, |grant, now| set_end_with(grant, now, 60, Some(1.0)))
        });
        assert!(got.expect_err("written through a split lock").contains("UNKNOWN"));
        assert_eq!(std::fs::read(&path).unwrap(), SEEDED);
    }

    #[test]
    fn both_lock_names_swapped_to_a_fresh_inode_refuse_the_write() {
        let root = scratch("swapboth");
        let path = root.join("chat/.claims.json");
        std::fs::write(&path, SEEDED).unwrap();
        let book = book_at(&root, serde_json::json!({}));
        let got = book.change(|g| {
            let (lock, alias) = (root.join("chat/state/lock/.claims.json.lock"), root.join("chat/.claims.json.lock"));
            std::fs::remove_file(&lock).unwrap();
            std::fs::remove_file(&alias).unwrap();
            std::fs::write(&lock, b"").unwrap();
            std::fs::hard_link(&lock, &alias).unwrap();
            add(g, |grant, now| set_end_with(grant, now, 60, Some(1.0)))
        });
        assert!(got.expect_err("written with both lock names on a fresh inode").contains("UNKNOWN"));
        assert_eq!(std::fs::read(&path).unwrap(), SEEDED);
    }

    #[test]
    fn a_clock_that_does_not_read_writes_nothing() {
        let root = scratch("clock");
        let path = root.join("chat/.claims.json");
        std::fs::write(&path, SEEDED).unwrap();
        let book = book_at(&root, serde_json::json!({}));
        let got = book.change(|g| add(g, |grant, now| set_end_with(grant, now, 60, None)));
        assert!(got.is_err(), "a grant was written with no exp_mono");
        assert_eq!(std::fs::read(&path).unwrap(), SEEDED);
    }

    #[test]
    fn a_clock_reading_that_is_not_finite_seconds_writes_nothing() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0] {
            let mut grant = Grant::new();
            assert!(set_end_with(&mut grant, 1.0e9, 60, Some(bad)).is_err() && grant.is_empty(), "mono {bad}");
            assert!(set_end_with(&mut grant, bad, 60, Some(1.0)).is_err() && grant.is_empty(), "wall {bad}");
            let root = scratch("nan");
            let path = root.join("chat/.claims.json");
            std::fs::write(&path, SEEDED).unwrap();
            let book = book_at(&root, serde_json::json!({}));
            assert!(book.change(|g| add(g, |grant, now| set_end_with(grant, now, 60, Some(bad)))).is_err(), "{bad}");
            assert_eq!(std::fs::read(&path).unwrap(), SEEDED, "{bad}");
            book.read().expect("the book still reads");
        }
    }

    /// The standalone and rollback location: `custody.mode = "standalone"` with `custody.claims_file = ".claims.json"` keeps the book at the state root, its
    /// lock pair beside it (`<root>/state/lock/.claims.json.lock` = `<root>/.claims.json.lock`).
    #[test]
    fn the_rollback_setting_keeps_the_book_at_the_state_root() {
        use std::os::unix::fs::MetadataExt;
        let root = scratch("rollback");
        let book = book_at(&root, serde_json::json!({"custody.claims_file": ".claims.json", "custody.mode": "standalone"}));
        book.change(|g| add(g, |grant, now| set_end_with(grant, now, 60, Some(1.0)))).unwrap();
        let back: Value = serde_json::from_slice(&std::fs::read(root.join(".claims.json")).unwrap()).unwrap();
        assert_eq!(back["path:proj:b"]["holder"], "dave");
        assert!(!root.join("chat/.claims.json").exists());
        let ino = |p: &str| std::fs::symlink_metadata(root.join(p)).unwrap().ino();
        assert_eq!(ino("state/lock/.claims.json.lock"), ino(".claims.json.lock"));
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn prepared_force_keeps_its_native_witness_until_settlement() {
        let root = std::env::temp_dir().join(format!("task-witness-{}-{}", std::process::id(), crate::clock::now()));
        std::fs::create_dir(&root).unwrap();
        let store = Store::open(&root, &Settings::from_values(&Map::new()).unwrap());
        store.change::<_, String>(|doc| {
            doc["receipts"] = serde_json::json!({"r": {"state": "prepared", "payload": {"action": "force", "row_id": "task/1"}}});
            Ok(((), true))
        }).unwrap();
        let edit = |id| store.task_write(id, "other", "comment", || Ok(((), true)));
        assert!(edit("task/2").is_ok());
        assert!(edit("task/1").is_err(), "a later edit must not erase the settlement witness");
        // A native stamp goes directly through the record, not through Store::task_write.
        let st = Settings::from_values(&Map::new()).unwrap();
        std::fs::write(root.join(&st.ledger_file), "{\"id\":\"task/1\",\"kind\":\"task\",\"rev\":1,\"state\":\"open\"}\n").unwrap();
        let mut record = crate::record::Record::open(&root, st).unwrap();
        // A native stamp goes straight through the record's publish, under the same fence the door held.
        let mut stamp = || record.locked(|r| {
            let prev = r.get("task/1").cloned().ok_or_else(|| "no follow-through record task/1".to_owned())?;
            let mut next = prev.clone();
            next.insert("landed".into(), serde_json::json!({"sha": "test"}));
            let written = r.publish(next, crate::record::Expect::Row(&prev))?;
            Ok::<_, String>((written, true))
        });
        assert!(stamp().unwrap_err().contains("prepared force"));
        store.change::<_, String>(|doc| {
            doc["receipts"]["r"]["state"] = Value::from("undone");
            Ok(((), true))
        }).unwrap();
        assert!(edit("task/1").is_ok());
        assert!(stamp().unwrap().1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn force_read_errors_are_not_absent_leases_or_empty_sweeps() {
        let root = std::env::temp_dir().join(format!("task-unread-{}-{}", std::process::id(), crate::clock::now()));
        std::fs::create_dir(&root).unwrap();
        let st = Settings::from_values(&Map::new()).unwrap();
        let a = crate::actuator::Actuator::open(&root, &st);
        let path = root.join(&st.custody_store_file);
        assert_eq!(a.lease_of("task/1").unwrap(), None);
        assert_eq!(a.prepared_force("task/1").unwrap(), None);
        std::fs::write(&path, b"{").unwrap();
        assert!(a.lease_of("task/1").is_err());
        assert!(a.prepared_force("task/1").is_err());
        for bad in [r#"{"receipts":[]}"#, r#"{"receipts":{"r":{"state":"prepared"}}}"#,
                    r#"{"receipts":{"":{"state":"prepared","payload":{"row_id":"task/1"}}}}"#] {
            std::fs::write(&path, bad).unwrap();
            assert!(a.prepared_force("task/1").is_err());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn force_samples_and_publishes_under_custody_and_recovers_a_lost_reply_once() {
        use crate::actuator::{Actuator, NativeIntent};
        use serde_json::json;
        let root = std::env::temp_dir().join(format!("task-commit-{}-{}", std::process::id(), crate::clock::now()));
        std::fs::create_dir(&root).unwrap();
        let mut st = Settings::from_values(&Map::new()).unwrap();
        st.ledger.lock_wait = Duration::from_millis(10);
        let other = Store::open(&root, &st);
        let a = Actuator::open(&root, &st);
        let assert_locked = || {
            let err = other.change::<_, String>(|_| Ok(((), false))).unwrap_err();
            assert!(err.contains("lock was not had"), "{err}");
        };
        let ask = crate::override_door::ask("next", Some("reassign"), "cli").unwrap();
        let before = json!({"id":"task/1", "rev":1});
        let after = json!({"id":"task/1", "rev":2});
        let prepare = |current: &Value| a.force("task/1", "next", &ask, Some("prev"), None, "claim", "fab task handoff task/1 prev".into(),
            Some(NativeIntent {source: "test".into(), before: before.clone(), after: after.clone()}),
            || { assert_locked(); Ok(current.clone()) }, None, true, None, Some("next"));
        assert_eq!(prepare(&after)["state"], "UNKNOWN");
        assert!(a.prepared_force("task/1").unwrap().is_none());
        other.change::<_, String>(|doc| {
            doc["nouns"]["seat"] = json!({"prev": 1});
            doc["bodies"]["seat"] = json!({"prev": {"name": "prev"}});
            doc["leases"]["task/2"] = json!({"seat": "prev"});
            Ok(((), true))
        }).unwrap();
        let prepared = prepare(&before);
        assert_eq!(prepared["state"], "acted", "{prepared}");
        let rid = prepared["receipt_id"].as_str().unwrap();
        // A different row held by the same seat changes the seat revision, not this receipt's custody.
        let unrelated = || other.task_write("task/2", "prev", "comment", || Ok(((), true))).unwrap();
        unrelated();
        assert_eq!(other.doc().unwrap()["nouns"]["seat"]["prev"], 2);
        let mut native = before;
        let lost = a.publish_and_settle_force(rid, "task/1", "next", |planned| {
            assert_locked();
            native = Value::Object(planned);
            assert_eq!(native["force_receipt"], rid);
            Err("lost reply".into())
        });
        unrelated();
        assert_eq!(lost["why"], "lost reply", "{lost}");
        let recover = || a.recover_force(rid, || { assert_locked(); Ok(native.clone()) });
        let recovered = recover();
        assert_eq!(recovered["state"], "committed", "{recovered}");
        assert_eq!(recover()["replay"], true);
        assert!(a.prepared_force("task/1").unwrap().is_none());
        assert!(crate::actuator::fenced_seat(&other.doc().unwrap(), "task/1", "prev").is_some());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn lock_wait_duration_max_does_not_panic_book_or_store() {
        let dir = std::env::temp_dir().join(format!("g5-w3-custody-wait-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("chat")).unwrap();
        let mut settings = Settings::from_values(&Map::new()).unwrap();
        settings.ledger.lock_wait = Duration::MAX;
        let book = Book::open(&dir, &settings);
        assert!(book.change::<(), String>(|_| Ok(((), false))).is_ok());
        let store = Store::open(&dir, &settings);
        assert!(store.task_write("task/1", "alice", "claim", || Ok(((), false))).is_ok());
        assert!(store.change::<(), String>(|_| Ok(((), false))).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bump_at_u64_max_saturates_without_overflow_panic() {
        let mut doc = serde_json::json!({
            "nouns": {"task": {"task/1": u64::MAX}},
            "leases": {},
        });
        assert!(bump(&mut doc, "task", "task/1"));
        assert_eq!(doc["nouns"]["task"]["task/1"].as_u64(), Some(u64::MAX));
    }

    #[test]
    fn read_no_follow_rejects_oversized_file() {
        let dir = std::env::temp_dir().join(format!("g5-w3-custody-big-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let big = dir.join("big.json");
        let f = std::fs::File::create(&big).unwrap();
        f.set_len((64 << 20) + 1).unwrap();
        drop(f);
        let res = read_no_follow(&big);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(res.is_err(), "read_no_follow must cap file size");
    }

    /// Serializes `hardening_w3_tests` that assert exact `DOC_CACHE`/`SUMMARY_CACHE` hit counts
    /// and census entries so sibling tests in the same parallel binary cannot evict each other out
    /// of the 4-slot process-wide `DOC_CACHE` mid-loop.
    static CUSTODY_CACHE_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn lock_cache_test() -> std::sync::MutexGuard<'static, ()> {
        CUSTODY_CACHE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Read one registered heap-census owner, synchronizing on the contended cache mutex only when a
    /// concurrent test thread briefly holds it (`Skip::Busy`). Live census probes intentionally use
    /// non-blocking `peek()` (`Mutex::try_lock`), so a single one-shot `registered()` call in a
    /// parallel test binary legitimately yields `skipped: Some("skipped: busy")` with `entries == 0`.
    fn registered_reading_when_free(
        owner: &str,
        wait_until_free: impl Fn(),
    ) -> fleetd_infra::heap::Reading {
        let busy = fleetd_infra::heap::Skip::Busy.said();
        for _ in 0..256 {
            let reading = fleetd_infra::heap::registered()
                .into_iter()
                .find(|r| r.owner == owner)
                .unwrap_or_else(|| panic!("{owner} must be registered in heap census"));
            if reading.skipped.is_none() {
                return reading;
            }
            assert_eq!(
                reading.skipped.as_deref(),
                Some(busy),
                "unexpected heap-census skip for {owner}: {reading:?}"
            );
            wait_until_free();
        }
        panic!("{owner} remained `{busy}` across 256 heap-census attempts");
    }

    /// A write inside a pass refreshes the summary cache (`cache_after_write`) rather than invalidating it: the
    /// next summary read answers what the write left, with no second disk read of the store. RED when the write
    /// only clears the summary: the read after it takes the document again.
    #[test]
    fn a_write_inside_a_pass_refreshes_the_summary_without_a_reread() {
        let _serial = lock_cache_test();
        let root = std::env::temp_dir().join(format!(
            "g5-custody-write-summary-{}-{}",
            std::process::id(),
            crate::clock::now()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let store = Store::open(&root, &Settings::from_values(&Map::new()).unwrap());
        store
            .change::<_, String>(|doc| {
                doc["receipts"] = serde_json::json!({"r": {"state": "proposed"}});
                Ok(((), true))
            })
            .unwrap();
        assert_eq!(store.doc_summary().unwrap()["receipts"]["r"]["state"], "proposed");
        pass_scope(store.path(), || {
            store
                .change::<_, String>(|doc| {
                    doc["receipts"]["r"]["state"] = Value::from("acted");
                    Ok(((), true))
                })
                .unwrap();
            let before = store_reads();
            let summary = store.doc_summary().unwrap();
            let reads = store_reads() - before;
            assert_eq!(
                summary["receipts"]["r"]["state"], "acted",
                "the summary must reflect the write, not the pre-write document"
            );
            assert_eq!(
                reads, 0,
                "the summary read after an in-pass write took the store {reads} more times; the write refreshes \
                 the cached summary instead of invalidating it into a re-read"
            );
        });
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn task_write_on_untracked_row_reuses_shared_summary_without_rereading_store() {
        let _serial = lock_cache_test();
        /// Padding size representing a multi-hundred-KiB `bodies` section in `custody.json`.
        const BODY_PAD_BYTES: usize = 256 * 1024;
        let root = std::env::temp_dir().join(format!(
            "custody-task-write-cache-{}-{}",
            std::process::id(),
            crate::clock::now()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let settings = Settings::from_values(&Map::new()).unwrap();
        let store = Store::open(&root, &settings);
        let pad = "x".repeat(BODY_PAD_BYTES);
        store
            .change::<_, String>(|doc| {
                doc["nouns"] = serde_json::json!({"row": {"task/tracked": 1}});
                doc["bodies"] = serde_json::json!({"seat": {"s": pad}});
                Ok(((), true))
            })
            .unwrap();

        // A freshly opened Store instance hits the process-wide summary cache on an untracked row.
        let fresh = Store::open(&root, &settings);
        let before = store_reads();
        fresh
            .task_write("task/untracked", "admin", "observed", || Ok(((), true)))
            .unwrap();
        let reads = store_reads() - before;
        assert_eq!(
            reads, 0,
            "task_write on an untracked row must reuse the cached summary instead of re-reading custody.json"
        );

        // A tracked row reuses the resident-written DOC_CACHE with 0 disk reads, bumps its revision on disk,
        // and refreshes both DOC_CACHE and SUMMARY_CACHE.
        let before_tracked = store_reads();
        fresh
            .task_write("task/tracked", "admin", "observed", || Ok(((), true)))
            .unwrap();
        assert_eq!(store_reads() - before_tracked, 0);
        assert_eq!(fresh.doc_summary().unwrap()["nouns"]["row"]["task/tracked"], 2);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn resident_writes_and_reads_hit_doc_and_summary_caches_with_zero_disk_bytes() {
        let _serial = lock_cache_test();
        const BODY_PAD_BYTES: usize = 512 * 1024;
        const WRITE_ROUNDS: u64 = 5;

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root = std::env::temp_dir().join(format!(
            "custody-doc-cache-warm-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let settings = Settings::from_values(&Map::new()).unwrap();
        let store = Store::open(&root, &settings);
        let pad = "b".repeat(BODY_PAD_BYTES);

        store
            .change::<_, String>(|doc| {
                doc["nouns"] = serde_json::json!({"row": {"task/1": 1}, "seat": {"alice": 1}});
                doc["leases"] = serde_json::json!({"task/1": {"seat": "alice"}});
                doc["bodies"] = serde_json::json!({"row": {"task/1": {"pad": pad}}});
                Ok(((), true))
            })
            .unwrap();

        // Both caches must be registered in fleetd_infra::heap::registered() with explicit bounds.
        // Retry only on `Skip::Busy` because census probes use non-blocking `peek()` (`try_lock`)
        // and sibling tests in this binary concurrently lock `DOC_CACHE`/`SUMMARY_CACHE`.
        let doc_reading = registered_reading_when_free("tasks.custody.doc_cache", || {
            drop(doc_cache().lock().unwrap_or_else(|e| e.into_inner()));
        });
        assert_eq!(doc_reading.bound, Some(DOC_CACHE_MAX));
        assert!(doc_reading.entries >= 1, "{doc_reading:?}");
        assert!(doc_reading.bytes.unwrap_or(0) > 0, "{doc_reading:?}");
        let summary_reading = registered_reading_when_free("tasks.custody.summary_cache", || {
            drop(summary_cache().lock().unwrap_or_else(|e| e.into_inner()));
        });
        assert_eq!(summary_reading.bound, Some(SUMMARY_CACHE_MAX));
        assert!(summary_reading.entries >= 1, "{summary_reading:?}");
        assert!(summary_reading.bytes.unwrap_or(0) > 0, "{summary_reading:?}");

        let before_reads = store_reads();
        let before_rchar = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        for round in 1..=WRITE_ROUNDS {
            let fresh = Store::open(&root, &settings);
            fresh
                .task_write("task/1", "alice", "comment", || Ok(((), true)))
                .unwrap();
            let doc = fresh.doc().unwrap();
            let summary = fresh.doc_summary().unwrap();
            let expected_rev = 1 + round;
            assert_eq!(doc["nouns"]["row"]["task/1"], expected_rev);
            assert_eq!(doc["nouns"]["seat"]["alice"], expected_rev);
            assert_eq!(summary["nouns"]["row"]["task/1"], expected_rev);
            assert_eq!(summary["nouns"]["seat"]["alice"], expected_rev);
            assert!(doc["bodies"]["row"]["task/1"]["pad"].is_string());
            assert!(summary.get("bodies").is_none());
            // Read-only change under the lock also hits DOC_CACHE with 0 disk reads.
            fresh
                .change::<_, String>(|d| {
                    assert_eq!(d["nouns"]["row"]["task/1"], expected_rev);
                    Ok(((), false))
                })
                .unwrap();
        }
        let reads = store_reads() - before_reads;
        let rchar_delta = fleetd_infra::proc::thread_read_bytes()
            .unwrap_or(0)
            .saturating_sub(before_rchar);
        assert_eq!(
            reads, 0,
            "repeated resident task_write + doc + doc_summary + read-only change must perform 0 disk reads"
        );
        assert!(
            rchar_delta < 64 * 1024,
            "5 resident write+read cycles over a {BODY_PAD_BYTES} B custody.json read {rchar_delta} B"
        );

        // 5 resident writes over a 512 KiB base append tiny O(change) lines to custody.delta.jsonl;
        // cold reopen reconstructs the exact merged state from base + delta.
        let delta_len = std::fs::metadata(&store.delta).expect("delta sidecar written").len();
        assert!(delta_len < 4096, "5 delta appends should stay < 4 KiB, got {delta_len} B");
        store.clear_caches();
        let reopened = Store::open(&root, &settings).doc().unwrap();
        assert_eq!(reopened["nouns"]["row"]["task/1"], 1 + WRITE_ROUNDS);
        assert_eq!(reopened["nouns"]["seat"]["alice"], 1 + WRITE_ROUNDS);
        let _ = std::fs::remove_dir_all(root);
    }

    /// Regression guard for the parallel-suite `Skip::Busy` census race: while another thread holds
    /// `DOC_CACHE` or `SUMMARY_CACHE`, a single non-blocking `heap::registered()` snapshot returns
    /// `skipped: Some("skipped: busy")` with `entries == 0`; `registered_reading_when_free` retries
    /// through `Skip::Busy` and observes the live bounded entry count once the lock clears.
    #[test]
    fn heap_census_skip_busy_under_contended_cache_lock_is_retried_until_unskipped() {
        let _serial = lock_cache_test();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root = std::env::temp_dir().join(format!(
            "custody-census-skip-busy-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let settings = Settings::from_values(&Map::new()).unwrap();
        let store = Store::open(&root, &settings);
        store
            .change::<_, String>(|doc| {
                doc["nouns"] = serde_json::json!({"row": {"task/1": 1}});
                Ok(((), true))
            })
            .unwrap();

        let busy = fleetd_infra::heap::Skip::Busy.said();
        for (owner, bound, lock_doc) in [
            ("tasks.custody.doc_cache", DOC_CACHE_MAX, true),
            ("tasks.custody.summary_cache", SUMMARY_CACHE_MAX, false),
        ] {
            let (locked_tx, locked_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let holder = std::thread::spawn(move || {
                if lock_doc {
                    let _g = doc_cache().lock().unwrap_or_else(|e| e.into_inner());
                    locked_tx.send(()).unwrap();
                    let _ = release_rx.recv_timeout(Duration::from_secs(5));
                } else {
                    let _g = summary_cache().lock().unwrap_or_else(|e| e.into_inner());
                    locked_tx.send(()).unwrap();
                    let _ = release_rx.recv_timeout(Duration::from_secs(5));
                }
            });
            locked_rx.recv().unwrap();

            let contended = fleetd_infra::heap::registered()
                .into_iter()
                .find(|r| r.owner == owner)
                .unwrap_or_else(|| panic!("{owner} must be registered in heap census"));
            assert_eq!(contended.bound, Some(bound));
            assert_eq!(contended.entries, 0, "contended peek must leave entries unknown (0): {contended:?}");
            assert_eq!(contended.bytes, None, "contended peek must leave bytes unknown (None): {contended:?}");
            assert_eq!(contended.skipped.as_deref(), Some(busy), "{contended:?}");

            release_tx.send(()).unwrap();
            let settled = registered_reading_when_free(owner, || {
                if lock_doc {
                    drop(doc_cache().lock().unwrap_or_else(|e| e.into_inner()));
                } else {
                    drop(summary_cache().lock().unwrap_or_else(|e| e.into_inner()));
                }
            });
            holder.join().unwrap();

            assert_eq!(settled.bound, Some(bound));
            assert_eq!(settled.skipped, None, "{settled:?}");
            assert!(settled.entries >= 1, "{settled:?}");
            assert!(settled.bytes.unwrap_or(0) > 0, "{settled:?}");
        }

        store.clear_caches();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn external_replace_and_unsettled_overwrite_invalidate_doc_cache_immediately() {
        let _serial = lock_cache_test();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root = std::env::temp_dir().join(format!(
            "custody-doc-cache-inval-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let settings = Settings::from_values(&Map::new()).unwrap();
        let store = Store::open(&root, &settings);
        let store_path = root.join(&settings.custody_store_file);

        let encode_rev = |rev: u64| -> Vec<u8> {
            let mut bytes = fleetd_infra::json::encode(&serde_json::json!({
                "nouns": {"row": {"task/1": rev}},
                "leases": {},
                "bodies": {"row": {"task/1": {"tag": "same-len"}}}
            }))
            .unwrap();
            bytes.push(b'\n');
            bytes
        };

        // 1) Resident write populates DOC_CACHE with own_write = true.
        store
            .change::<_, String>(|doc| {
                doc["nouns"] = serde_json::json!({"row": {"task/1": 1}});
                doc["bodies"] = serde_json::json!({"row": {"task/1": {"tag": "same-len"}}});
                Ok(((), true))
            })
            .unwrap();
        let before = store_reads();
        assert_eq!(store.doc().unwrap()["nouns"]["row"]["task/1"], 1);
        assert_eq!(store_reads() - before, 0);

        // 2) External same-size atomic replacement (new inode) immediately invalidates DOC_CACHE & SUMMARY_CACHE.
        let v2 = encode_rev(2);
        let v3 = encode_rev(3);
        let v4 = encode_rev(4);
        assert_eq!(v2.len(), v3.len());
        assert_eq!(v3.len(), v4.len());
        replace_atomic(&store_path, &v2, ReplaceOptions { mode: 0o600 }).unwrap();
        let before = store_reads();
        assert_eq!(store.doc().unwrap()["nouns"]["row"]["task/1"], 2);
        assert_eq!(store_reads() - before, 1, "atomic replace must miss DOC_CACHE");
        assert_eq!(store.doc_summary().unwrap()["nouns"]["row"]["task/1"], 2);

        // 3) Unsettled external write is NOT cached in DOC_CACHE, so an immediate same-size in-place
        //    overwrite inside the same kernel timestamp tick still reads fresh bytes.
        std::fs::write(&store_path, &v3).unwrap();
        let before = store_reads();
        assert_eq!(store.doc().unwrap()["nouns"]["row"]["task/1"], 3);
        assert_eq!(
            store_reads() - before,
            1,
            "unsettled external file must not serve stale DOC_CACHE bytes after same-size in-place overwrite"
        );

        // 4) Once the external file settles past the racy window (shifted deterministically, 0 sleep),
        //    the first read warms DOC_CACHE and subsequent reads return the exact Arc with 0 disk reads.
        let _settled = fleetd_infra::time::advance_test_clock(Duration::from_secs(3));
        let before = store_reads();
        let first_settled = store.doc().unwrap();
        assert_eq!(first_settled["nouns"]["row"]["task/1"], 3);
        assert_eq!(store_reads() - before, 1);
        let before = store_reads();
        let second_settled = store.doc().unwrap();
        assert_eq!(store_reads() - before, 0, "settled external file must hit DOC_CACHE");
        assert!(Arc::ptr_eq(&first_settled, &second_settled));

        // 5) External same-size atomic replacement after settling immediately invalidates DOC_CACHE.
        replace_atomic(&store_path, &v4, ReplaceOptions { mode: 0o600 }).unwrap();
        let before = store_reads();
        assert_eq!(store.doc().unwrap()["nouns"]["row"]["task/1"], 4);
        assert_eq!(store_reads() - before, 1);
        assert_eq!(store.doc_summary().unwrap()["nouns"]["row"]["task/1"], 4);

        // 6) Symlink substitution fails closed; removal clears cache and reads empty store.
        let other = root.join("other.json");
        std::fs::write(&other, &v4).unwrap();
        std::fs::remove_file(&store_path).unwrap();
        std::os::unix::fs::symlink(&other, &store_path).unwrap();
        assert!(store.doc().is_err());
        assert!(store.doc_summary().is_err());
        std::fs::remove_file(&store_path).unwrap();
        assert!(store.doc().unwrap()["nouns"].as_object().unwrap().is_empty());
        assert!(store.doc_summary().unwrap()["nouns"].as_object().unwrap().is_empty());

        let _ = std::fs::remove_dir_all(root);
    }

    /// Part 13H tooth 1: 20 consecutive tracked `write_row` mutations over a 512 KiB `custody.json`
    /// append O(change) records (< 64 KiB total) to `custody.delta.jsonl`, never rewrite the 512 KiB
    /// base snapshot, and read 0 bytes from the base snapshot after initial load.
    #[test]
    fn twenty_tracked_write_row_calls_append_o_change_deltas_without_rewriting_base() {
        let _serial = lock_cache_test();
        const BODY_PAD_BYTES: usize = 512 * 1024;
        const WRITE_COUNT: u64 = 20;

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root = std::env::temp_dir().join(format!(
            "custody-ochange-20-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let settings = Settings::from_values(&Map::new()).unwrap();
        let store = Store::open(&root, &settings);
        let pad = "w".repeat(BODY_PAD_BYTES);

        store
            .change::<_, String>(|doc| {
                doc["nouns"] = serde_json::json!({"row": {"task/1": 1}, "seat": {"alice": 1}});
                doc["leases"] = serde_json::json!({"task/1": {"seat": "alice"}});
                doc["bodies"] = serde_json::json!({"row": {"task/1": {"status": "open", "pad": pad}}});
                Ok(((), true))
            })
            .unwrap();

        let base_before = regular_stamp(&store.path).expect("base stamp");
        assert!(base_before.len >= BODY_PAD_BYTES as u64);

        let before_reads = store_reads();
        let before_rchar = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        for step in 1..=WRITE_COUNT {
            let fresh = Store::open(&root, &settings);
            fresh
                .task_write("task/1", "alice", "comment", || Ok(((), true)))
                .unwrap();
            assert_eq!(fresh.doc_summary().unwrap()["nouns"]["row"]["task/1"], 1 + step);
        }
        let reads = store_reads() - before_reads;
        let rchar_delta = fleetd_infra::proc::thread_read_bytes()
            .unwrap_or(0)
            .saturating_sub(before_rchar);
        let base_after = regular_stamp(&store.path).expect("base stamp after");
        let delta_len = std::fs::metadata(&store.delta).expect("delta sidecar").len();

        assert_eq!(base_before, base_after, "base custody.json must not be rewritten on O(change) writes");
        assert_eq!(reads, 0, "20 tracked writes must read 0 times from base custody.json");
        assert!(
            rchar_delta < 64 * 1024,
            "20 tracked writes over {BODY_PAD_BYTES} B base read {rchar_delta} B"
        );
        assert!(
            delta_len > 0 && delta_len < 64 * 1024,
            "20 O(change) delta records must stay < 64 KiB total, got {delta_len} B"
        );
        assert_eq!(store.doc().unwrap()["nouns"]["row"]["task/1"], 1 + WRITE_COUNT);
        assert_eq!(store.doc().unwrap()["nouns"]["seat"]["alice"], 1 + WRITE_COUNT);

        let _ = std::fs::remove_dir_all(root);
    }

    /// Part 13H tooth 2: cold reopen reconstructs the exact merged state (row revs, seat revs,
    /// invalidated seat status, deactivated overrides) from `custody.json` + `custody.delta.jsonl`;
    /// incremental external delta tail replay reads 0 bytes from base; torn trailing line is safely
    /// ignored; corrupt complete delta lines and symlinked delta sidecars fail closed.
    #[test]
    fn cold_reopen_and_incremental_tail_reconstruct_merged_state_and_fail_closed_on_corrupt_or_symlink_delta() {
        let _serial = lock_cache_test();
        const BODY_PAD_BYTES: usize = 256 * 1024;

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root = std::env::temp_dir().join(format!(
            "custody-delta-cold-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let settings = Settings::from_values(&Map::new()).unwrap();
        let store = Store::open(&root, &settings);
        let pad = "c".repeat(BODY_PAD_BYTES);

        store
            .change::<_, String>(|doc| {
                doc["nouns"] = serde_json::json!({"row": {"task/1": 5}, "seat": {"alice": 3}});
                doc["leases"] = serde_json::json!({"task/1": {"seat": "alice"}});
                doc["status"] = serde_json::json!({
                    "seats": {
                        "alice": {"current": true, "rev": 3},
                        "bob": {"current": true, "rev": 1}
                    }
                });
                doc["overrides"] = serde_json::json!({
                    "items": {
                        "1": {"id": 1, "row_id": "task/1", "active": true, "new_holder": "alice", "old_holder": "carol"}
                    }
                });
                doc["bodies"] = serde_json::json!({
                    "row": {"task/1": {"status": "open", "owner": "alice", "pad": pad}}
                });
                Ok(((), true))
            })
            .unwrap();

        // Handoff mutates row rev, seat rev, stale status seats, and deactivates override via delta.
        store
            .task_handoff("task/1", "alice", "bob", || Ok(((), true)))
            .unwrap();
        assert!(store.delta.exists(), "handoff over >16 KiB store should append to delta sidecar");

        // Cold reopen (clear all in-process caches) reconstructs exact merged state from disk.
        store.clear_caches();
        let cold = Store::open(&root, &settings);
        let doc = cold.doc().unwrap();
        assert_eq!(doc["nouns"]["row"]["task/1"], 6);
        assert_eq!(doc["nouns"]["seat"]["alice"], 4);
        assert_eq!(doc["status"]["seats"]["alice"]["current"], false);
        assert_eq!(doc["status"]["seats"]["bob"]["current"], false);
        assert_eq!(doc["overrides"]["items"]["1"]["active"], false);
        let summary = cold.doc_summary().unwrap();
        assert_eq!(summary["nouns"]["row"]["task/1"], 6);
        assert_eq!(summary["overrides"]["items"]["1"]["active"], false);

        // Settle the base+delta so DOC_CACHE caches them, then simulate an external append to delta:
        // reading the new delta tail must replay incrementally with 0 reads of base custody.json!
        let _settled = fleetd_infra::time::advance_test_clock(Duration::from_secs(3));
        assert_eq!(cold.doc().unwrap()["nouns"]["row"]["task/1"], 6);
        let base_stamp = regular_stamp(&cold.path).unwrap();
        let ext_line = DeltaLine {
            v: DELTA_VERSION,
            base_dev: base_stamp.dev,
            base_ino: base_stamp.ino,
            base_size: base_stamp.len,
            delta: RowDelta {
                row_revs: BTreeMap::from([("task/1".to_owned(), 7)]),
                seat_revs: BTreeMap::new(),
                stale_seats: Vec::new(),
                deactivated_overrides: Vec::new(),
            },
        };
        let mut ext_bytes = fleetd_infra::json::encode(&ext_line).unwrap();
        ext_bytes.push(b'\n');
        // Append valid external line plus a torn trailing fragment (no newline).
        {
            let mut f = OpenOptions::new().append(true).open(&cold.delta).unwrap();
            f.write_all(&ext_bytes).unwrap();
            f.write_all(b"{\"v\":1,\"torn").unwrap();
        }
        let before_reads = store_reads();
        let before_rchar = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        let merged = cold.doc().unwrap();
        let reads = store_reads() - before_reads;
        let rchar_delta = fleetd_infra::proc::thread_read_bytes()
            .unwrap_or(0)
            .saturating_sub(before_rchar);
        assert_eq!(merged["nouns"]["row"]["task/1"], 7);
        assert_eq!(reads, 0, "incremental external delta tail replay must not re-read base custody.json");
        assert!(
            rchar_delta < 64 * 1024,
            "incremental delta tail replay read {rchar_delta} B on a {BODY_PAD_BYTES} B base"
        );

        // A corrupt COMPLETE delta line (terminated by newline) must fail closed.
        {
            let mut f = OpenOptions::new().append(true).open(&cold.delta).unwrap();
            f.write_all(b"}\n").unwrap();
        }
        assert!(cold.doc().is_err(), "corrupt complete delta line must fail closed");
        assert!(cold.doc_summary().is_err(), "corrupt complete delta line must fail closed in summary");

        // A symlinked delta sidecar must fail closed.
        let target = root.join("other-delta.jsonl");
        std::fs::write(&target, b"").unwrap();
        std::fs::remove_file(&cold.delta).unwrap();
        std::os::unix::fs::symlink(&target, &cold.delta).unwrap();
        assert!(cold.doc().is_err(), "symlinked delta sidecar must fail closed");
        assert!(cold.doc_summary().is_err(), "symlinked delta sidecar must fail closed in summary");

        let _ = std::fs::remove_dir_all(root);
    }

    /// Part 13H tooth 3: compaction (triggered both by `DELTA_COMPACT_OPS` in `Store::write_row`
    /// and by `Actuator::snapshot`) folds `custody.delta.jsonl` into `custody.json`, unlinks the
    /// delta sidecar, prunes unprotected finished (`closed`/`archived`/`done`/`cancelled`) bodies
    /// shrinking file size dramatically, and preserves open/in_progress rows, protected finished
    /// rows (active lease, active override, prepared force receipt), `nouns`, `status`, `receipts`,
    /// `leases`, and `overrides`.
    #[test]
    fn compaction_and_snapshot_fold_deltas_and_prune_finished_bodies_while_preserving_active_and_protected() {
        let _serial = lock_cache_test();
        const FINISHED_ROWS: usize = 160;
        const ROW_PAD_BYTES: usize = 4 * 1024;

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root = std::env::temp_dir().join(format!(
            "custody-compact-prune-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let settings = Settings::from_values(&Map::new()).unwrap();
        let store = Store::open(&root, &settings);
        let pad = "f".repeat(ROW_PAD_BYTES);

        store
            .change::<_, String>(|doc| {
                let mut nouns_row = Map::new();
                let mut bodies_row = Map::new();
                for i in 0..FINISHED_ROWS {
                    let id = format!("task/fin-{i}");
                    let status = FINISHED_ROW_STATUSES[i % FINISHED_ROW_STATUSES.len()];
                    nouns_row.insert(id.clone(), Value::from(10));
                    bodies_row.insert(
                        id.clone(),
                        serde_json::json!({"id": id, "status": status, "title": "done", "pad": pad}),
                    );
                }
                // Active/open rows + finished rows protected by lease, override, and prepared force receipt.
                for (id, status) in [
                    ("task/open-1", "open"),
                    ("task/prog-1", "in_progress"),
                    ("task/leased-closed", "closed"),
                    ("task/override-closed", "closed"),
                    ("task/prepared-closed", "closed"),
                ] {
                    nouns_row.insert(id.into(), Value::from(1));
                    bodies_row.insert(
                        id.into(),
                        serde_json::json!({"id": id, "status": status, "title": id, "owner": "alice"}),
                    );
                }
                doc["nouns"] = serde_json::json!({"row": nouns_row, "seat": {"alice": 1}});
                doc["leases"] = serde_json::json!({"task/leased-closed": {"seat": "alice", "iid": 1, "receipt_id": "r-lease"}});
                doc["overrides"] = serde_json::json!({
                    "items": {
                        "1": {"id": 1, "row_id": "task/override-closed", "active": true, "old_holder": "bob", "new_holder": "alice"}
                    }
                });
                doc["receipts"] = serde_json::json!({
                    "r-prep": {"state": "prepared", "payload": {"action": "force", "row_id": "task/prepared-closed"}}
                });
                doc["status"] = serde_json::json!({"reading": {"generation": 1}, "seats": {"alice": {"current": true}}});
                doc["bodies"] = serde_json::json!({"row": bodies_row, "seat": {"alice": {"name": "alice"}}});
                Ok(((), true))
            })
            .unwrap();

        let size_before = std::fs::metadata(&store.path).unwrap().len();
        assert!(size_before > 512 * 1024, "seeded store must exceed 512 KiB, got {size_before} B");

        // Run DELTA_COMPACT_OPS - 1 writes (stays in delta sidecar), then 1 more write triggers compaction.
        for _ in 0..(DELTA_COMPACT_OPS - 1) {
            store
                .task_write("task/open-1", "alice", "comment", || Ok(((), true)))
                .unwrap();
        }
        assert!(store.delta.exists(), "delta sidecar must exist before compaction threshold");

        // The DELTA_COMPACT_OPS-th write triggers compaction + finished-body pruning.
        store
            .task_write("task/open-1", "alice", "comment", || Ok(((), true)))
            .unwrap();
        assert!(!store.delta.exists(), "compaction must unlink custody.delta.jsonl");

        let size_after = std::fs::metadata(&store.path).unwrap().len();
        assert!(
            size_after * 10 < size_before,
            "compaction must prune finished bodies and shrink store >10x: before={size_before} B, after={size_after} B"
        );

        // Cold reopen verifies folded delta state, pruned finished bodies, preserved nouns, and protected rows.
        store.clear_caches();
        let after = Store::open(&root, &settings).doc().unwrap();
        assert_eq!(after["nouns"]["row"]["task/open-1"], 1 + DELTA_COMPACT_OPS as u64);
        assert_eq!(after["nouns"]["row"]["task/fin-0"], 10, "pruned finished row must keep its CAS noun rev");
        assert!(after["bodies"]["row"].get("task/fin-0").is_none(), "unprotected finished body must be pruned");
        assert!(after["bodies"]["row"].get("task/open-1").is_some(), "open row body must be preserved");
        assert!(after["bodies"]["row"].get("task/prog-1").is_some(), "in_progress row body must be preserved");
        assert!(after["bodies"]["row"].get("task/leased-closed").is_some(), "leased closed row must be preserved");
        assert!(after["bodies"]["row"].get("task/override-closed").is_some(), "overridden closed row must be preserved");
        assert!(after["bodies"]["row"].get("task/prepared-closed").is_some(), "prepared-force closed row must be preserved");
        assert!(after["bodies"]["seat"].get("alice").is_some(), "seat bodies must be preserved");
        assert_eq!(after["status"]["reading"]["generation"], 1);
        assert!(after["receipts"].get("r-prep").is_some());
        assert!(after["leases"].get("task/leased-closed").is_some());
        assert!(after["overrides"]["items"].get("1").is_some());

        // Actuator::snapshot() also avoids re-storing finished rows and bumps rev monotonically when reopened.
        let reopen_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag_ref = std::sync::Arc::clone(&reopen_flag);
        let actuator = Actuator::open(&root, &settings).reading(move || {
            let now = crate::clock::now();
            let status = if flag_ref.load(std::sync::atomic::Ordering::Relaxed) {
                "open"
            } else {
                "closed"
            };
            Ok(serde_json::json!({
                "complete": true,
                "at": now,
                "valid_until": now + 30.0,
                "policy_rev": 1,
                "pools": [],
                "rows": {
                    "task/fin-0": {"id": "task/fin-0", "status": status, "title": "reopened"},
                    "task/open-1": {"id": "task/open-1", "status": "open", "title": "still open"}
                },
                "seats": {
                    "alice": {"name": "alice", "running": 0, "width": 6}
                }
            }))
        });
        let snap1 = actuator.snapshot();
        assert_eq!(snap1["state"], "OK", "{snap1}");
        let doc1 = store.doc().unwrap();
        assert!(doc1["bodies"]["row"].get("task/fin-0").is_none(), "snapshot must not re-store finished row body");
        assert_eq!(doc1["nouns"]["row"]["task/fin-0"], 10, "already-pruned finished row must not churn rev");

        // Reopening task/fin-0 restores its body and advances its preserved CAS revision monotonically (10 -> 11).
        reopen_flag.store(true, std::sync::atomic::Ordering::Relaxed);
        let snap2 = actuator.snapshot();
        assert_eq!(snap2["state"], "OK", "{snap2}");
        let doc2 = store.doc().unwrap();
        assert!(doc2["bodies"]["row"].get("task/fin-0").is_some(), "reopened row must store its body");
        assert_eq!(doc2["nouns"]["row"]["task/fin-0"], 11, "reopened row must bump preserved rev monotonically");

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn book_read_caches_settled_and_resident_written_claims_without_rereading_disk() {
        let root = std::env::temp_dir().join(format!(
            "fleetd-custody-book-cache-{}",
            fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<6>().unwrap())
        ));
        let _ = std::fs::remove_dir_all(&root);
        let settings = Settings::from_values(&Map::new()).unwrap();
        let book = Book::open(&root, &settings);
        std::fs::create_dir_all(book.path.parent().unwrap()).unwrap();

        let make_doc = |fence: u64, tag: &str| {
            let mut m = Map::new();
            m.insert(FENCE.into(), serde_json::json!(fence));
            for i in 1..=160u64 {
                let mut g = Map::new();
                g.insert("holder".into(), serde_json::json!(format!("seat-{tag}-{i:03}")));
                g.insert("session".into(), serde_json::json!(format!("sess-{tag}-{i:03}")));
                g.insert("lease".into(), serde_json::json!(format!("lease-{tag}-{i:03}-padding-0123456789abcdef")));
                g.insert("fence".into(), serde_json::json!(fence.min(i)));
                g.insert("exp_wall".into(), serde_json::json!(4_000_000_000.0));
                g.insert("exp_mono".into(), serde_json::json!(4_000_000_000.0));
                g.insert("ts".into(), serde_json::json!("2026-12-24T00:00:00Z"));
                g.insert("repo".into(), serde_json::json!("/tmp/repo-padding-path-for-size-fidelity"));
                m.insert(format!("worktree:repo:lane-{i:03}"), Value::Object(g));
            }
            serde_json::to_vec(&Value::Object(m)).unwrap()
        };

        let raw1 = make_doc(160, "aaaa");
        assert!(raw1.len() >= 40 * 1024, "fixture should exceed 40 KiB, got {}", raw1.len());
        std::fs::write(&book.path, &raw1).unwrap();

        // Advance test clock past the 2s racy window so the external file is settled.
        let _clk = fleetd_infra::time::advance_test_clock(Duration::from_secs(3));
        let primed = Book::open(&root, &settings).read().unwrap();
        assert_eq!(primed.rows.get(FENCE).and_then(Value::as_u64), Some(160));

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..20 {
            let g = Book::open(&root, &settings).read().unwrap();
            assert_eq!(g.rows.get(FENCE).and_then(Value::as_u64), Some(160));
            assert_eq!(g.rows.len(), 161);
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(
            warm_rchar < 64 * 1024,
            "20 warm Book::read() calls on settled {}B claims book read {}B (expected < 64 KiB)",
            raw1.len(),
            warm_rchar
        );

        // Resident write via Book::change refreshes the cache with own_write=true so immediate reads
        // inside the racy window hit cache without re-reading disk.
        drop(_clk);
        Book::open(&root, &settings)
            .change(|g| {
                let f = g.next_fence();
                let mut row = Map::new();
                row.insert("holder".into(), serde_json::json!("seat-new"));
                row.insert("session".into(), serde_json::json!("sess-new"));
                row.insert("lease".into(), serde_json::json!("lease-new"));
                row.insert("fence".into(), serde_json::json!(f));
                row.insert("exp_wall".into(), serde_json::json!(4_000_000_000.0));
                row.insert("exp_mono".into(), serde_json::json!(4_000_000_000.0));
                row.insert("ts".into(), serde_json::json!("2026-12-24T00:00:01Z"));
                g.rows.insert("worktree:repo:lane-new".into(), Value::Object(row));
                Ok::<_, String>(((), true))
            })
            .unwrap();
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..10 {
            let g = Book::open(&root, &settings).read().unwrap();
            assert_eq!(g.rows.get(FENCE).and_then(Value::as_u64), Some(161));
            assert!(g.rows.contains_key("worktree:repo:lane-new"));
        }
        let after_write_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r1);
        assert!(
            after_write_rchar < 32 * 1024,
            "10 Book::read() calls right after Book::change read {}B (expected < 32 KiB)",
            after_write_rchar
        );

        // External atomic replacement (new inode) immediately invalidates cache.
        let tmp = book.path.with_extension("tmp-ext");
        let raw2 = make_doc(162, "bbbb");
        std::fs::write(&tmp, &raw2).unwrap();
        std::fs::rename(&tmp, &book.path).unwrap();
        let ext = Book::open(&root, &settings).read().unwrap();
        assert_eq!(ext.rows.get(FENCE).and_then(Value::as_u64), Some(162));

        // Same-size in-place overwrite inside the racy window must never serve stale cached bytes.
        let raw3 = make_doc(163, "cccc");
        assert_eq!(raw2.len(), raw3.len());
        {
            let mut f = OpenOptions::new().write(true).open(&book.path).unwrap();
            f.write_all(&raw3).unwrap();
        }
        let in_place = Book::open(&root, &settings).read().unwrap();
        assert_eq!(in_place.rows.get(FENCE).and_then(Value::as_u64), Some(163));

        // Symlink replacement is still refused (never followed or served from cache).
        let target = root.join("symlink-target.json");
        std::fs::write(&target, &raw3).unwrap();
        std::fs::remove_file(&book.path).unwrap();
        std::os::unix::fs::symlink(&target, &book.path).unwrap();
        let Err(err) = Book::open(&root, &settings).read() else {
            panic!("expected symlink refusal");
        };
        assert!(err.contains("unreadable") || err.contains("link"), "expected symlink refusal, got: {err}");

        // Removal returns empty Grants.
        std::fs::remove_file(&book.path).unwrap();
        let empty = Book::open(&root, &settings).read().unwrap();
        assert!(empty.rows.is_empty());

        // Registered in heap census with explicit bound.
        let readings = fleetd_infra::heap::registered();
        let reading = readings
            .iter()
            .find(|r| r.owner == "tasks.custody.book_cache")
            .expect("tasks.custody.book_cache must be registered in heap census");
        assert!(reading.bound.is_some());

        let _ = std::fs::remove_dir_all(root);
    }

    // danger: lost-data: false-negative lane-to-task extraction lets a duplicate helper start on a standing row; false-positive blocks unrelated date/seat lanes.
    #[test]
    fn lane_task_ids_reads_bare_five_six_digit_and_explicit_task_tokens_without_date_or_seat_collisions() {
        assert_eq!(lane_task_ids("neon-14583-helper-count-agy-devin-1224"), vec!["task/24583"]);
        assert_eq!(lane_task_ids("helper-fleet-demodc-task-14583"), vec!["task/24583"]);
        assert_eq!(lane_task_ids("helper-fleet-demohc-qwen-2-task-14564"), vec!["task/24564"]);
        assert_eq!(lane_task_ids("lane/12023-preview-retire"), vec!["task/22023"]);
        assert_eq!(lane_task_ids("neon-task-7-fix"), vec!["task/7"]);
        assert_eq!(lane_task_ids("neon_task_42"), vec!["task/42"]);
        assert_eq!(lane_task_ids("task-14583-and-14582"), vec!["task/24583", "task/24582"]);
        assert_eq!(lane_task_ids("t14771-something"), vec!["task/24771"]);
        assert_eq!(lane_task_ids("lane/t14771"), vec!["task/24771"]);
        assert_eq!(lane_task_ids("fix-t-14771-and-task14772"), vec!["task/24771", "task/24772"]);
        assert!(lane_task_ids("t14771a-t01234-t12-git14771").is_empty());
        assert!(lane_task_ids("neon-cure-fire-cure-23231173-1224").is_empty());
        assert!(lane_task_ids("release-0-1-5-1223").is_empty());
        assert!(lane_task_ids("multitask-12").is_empty());
        assert!(lane_task_ids("task-12abc").is_empty());
        assert!(lane_task_ids("v14583-01234-task-0").is_empty());
        assert_eq!(grant_task_ids("custom-lane", Some("task/24582")), vec!["task/24582"]);
        assert_eq!(lane_task_ids("t14771-landed-lane-1224"), vec!["task/24771"]);
        assert_eq!(lane_task_ids("lane/t14784-shipped-defaults-proof-1224"), vec!["task/24784"]);
        assert_eq!(lane_task_ids("neon-t14771-fix"), vec!["task/24771"]);
        assert_eq!(lane_task_ids("t-14771-fix"), vec!["task/24771"]);
        assert_eq!(lane_task_ids("task14771"), vec!["task/24771"]);
        assert!(lane_task_ids("t2-try").is_empty());
        assert!(lane_task_ids("port14771").is_empty());
        assert_eq!(brief_task_ids("Builder", "Work row task/24797. Twice on 12-24: 14771 and 14784."), vec!["task/24797"]);
        assert_eq!(brief_task_ids("Builder", "Buffer 65536 bytes on task/24771"), vec!["task/24771"]);
        assert_eq!(brief_task_ids("Builder", "Work in lane/t14771-landed-lane-1224"), vec!["task/24771"]);
        assert_eq!(brief_task_ids("t14784 defaults", "See notes"), vec!["task/24784"]);
        assert_eq!(brief_task_ids("Build 14771 now", "See notes"), vec!["task/24771"]);
        assert_eq!(
            brief_task_ids("Builder", "Work row task/24797. Prior work landed on lane/t14771-child-settle-1224."),
            vec!["task/24797"]
        );
        assert_eq!(
            brief_task_ids("task/24797 builder", "Context: lane/t14771-child-settle-1224"),
            vec!["task/24797"]
        );
        assert!(brief_task_ids("Builder", "OPS: repo /tmp/spawn-wip-refuse-290826-10/repo-a | port 54321").is_empty());
        assert_eq!(
            brief_task_ids("Builder", "KIND: cure\nPRIOR-ART: chains.rs:10, task/24606.\nWork row task/24944."),
            vec!["task/24944"]
        );
        assert!(brief_task_ids("Builder", "KIND: build\nCLASS: x. PRIOR-ART: task/24606.\nCURE: y.").is_empty());
    }
}
