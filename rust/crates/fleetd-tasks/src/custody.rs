//! The custody book: who holds which lease, until when. It is gen3's one book, not a copy of it: `custody.claims_file`
//! beneath the state root, by default `<chat>/.claims.json` (fabd/workclaims.py `ClaimOwner`), gen3's shape
//! `{resource: grant, "_fence": N}`, replaced whole while gen3's own lock is held: `<chat>/state/lock/.claims.json.lock`,
//! hard-linked to its historical name `<chat>/.claims.json.lock` so both names are one flocked inode (gen3
//! `_open_lock`). A lane either client claims is held for the other; gen3's existing rows are read as they stand.
//!
//! gen5 judges a grant by its wall-clock `exp_wall` (epoch seconds) and nothing else: gen3 judged by `exp_mono`, a
//! CLOCK_MONOTONIC reading, and the 12-03 00:13 PT reboot dropped every grant (fabd/workverb.py `gone_grant_proof`), so
//! a grant that carries no wall-clock end is not live here. gen5 still WRITES `exp_mono` beside it (`set_end`), never
//! reads it: gen3's `_sweep` (fleetd/workread_claims.py) keeps only rows whose `exp_mono` is ahead, so a gen5 grant
//! without one would be erased by gen3's next claim in the shared book. Grants this write does not own come back exactly
//! as they were read, fields gen5 does not model included; lapsed ones go at the next write, as gen3's `_sweep` drops
//! them.

use crate::settings::Settings;
use crate::text::repr;

/// The transactional custody actuator (gen3 fleetd/custody.py's task-custody half): snapshots, acts, the dated
/// status index and the durable outbox, over the same store document this module's task-write fence reads.
pub use crate::actuator::Actuator;
use fleetd_infra::fs::{replace_atomic, replace_atomic_checked, LockGuard, ReplaceError, ReplaceOptions};
use serde_json::{Map, Value};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The book's fence counter: every new grant takes the next value (gen3 `_fence`), which a push fence compares.
pub const FENCE: &str = "_fence";

pub type Grant = Map<String, Value>;

/// Stamp a grant's end, `ttl` seconds past `now`: the wall-clock `exp_wall` gen5 judges by, and the CLOCK_MONOTONIC
/// `exp_mono` gen3 judges and sweeps by (fabd/workclaims.py writes both), so the grant is live to both clients. A
/// monotonic clock that does not read fails the write closed: gen3 keeps no row without `exp_mono`.
pub fn set_end(grant: &mut Grant, now: f64, ttl: u64) -> Result<(), String> {
    set_end_with(grant, now, ttl, monotonic().ok())
}

/// CLOCK_MONOTONIC for a grant's `exp_mono`. A clock that does not read is an error, never a grant without one: gen3's
/// reader keeps no row without it. A writer that has more to write than the book reads it before anything else.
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

/// `set_end` over a given monotonic reading (`None`: the clock did not read). Each end is a finite JSON number from a
/// finite, non-negative reading, or nothing is stamped: `Value::from` writes NaN or an infinity as null, which gen3's
/// `_claims_decode` and gen5's own reader refuse for the whole book.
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

    /// Drop every grant that has ended (gen3 `_sweep` before a write).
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

    /// How a holder reads in a refusal (gen3 format_lease_holder): seat, session and the seconds left.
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

pub struct Book {
    path: PathBuf,
    /// gen3's canonical lock, `<book dir>/state/lock/<book>.lock`.
    lock: PathBuf,
    /// Its historical name, `<book dir>/<book>.lock`: the same inode, or the two clients do not exclude each other.
    alias: PathBuf,
    wait: Duration,
    poll: Duration,
}

impl Book {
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

    /// gen3's lock, held (fabd/workclaims.py `_open_lock`, `_legacy_lock`): the canonical name joins an alias already
    /// standing before it is opened, the alias joins the canonical once it is held, and both names must then be one
    /// regular file. Neither name is ever replaced to repair a split, since an old descriptor could still hold it.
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

    /// gen3 `validate`: the held descriptor is still what the canonical name names, and the alias is that same regular
    /// file, or the two clients no longer exclude each other. Proven at the hold and again just before a publish.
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

    /// The book's bytes and identity, gen3 `capture_claims`: opened without following a final link (a symlinked book is
    /// refused, never read through), a regular file, unchanged from its open to the end of the read and still the file
    /// its name names. Absent is `None`; anything else that does not read is an error, never empty.
    fn capture(&self) -> Result<Source, String> {
        match fleetd_infra::fs::capture_no_follow(&self.path) {
            Ok((bytes, m)) => Ok(Some(((m.dev(), m.ino(), m.size(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec()), bytes))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("claim state is unreadable: {} ({e}; a link is never followed)", self.path.display())),
        }
    }

    /// The grants now. A book that does not read is UNKNOWN, never empty. The read is gen3's `_claims_decode`
    /// (fleetd/workread.py): duplicate object members refuse, the document must be one object, every grant row must
    /// carry what gen3's writer always writes — a named holder, its session or none, its lease id, a positive fence,
    /// a wall-clock end and a timestamp — and `_fence` must be an integer at least the highest fence a row carries.
    /// `exp_mono` is the one field not required: gen5 never judges by it (see the module header), so a row that
    /// carries one must carry a number, and one that does not is still a grant.
    pub fn read(&self) -> Result<Grants, String> {
        Book::decode(self.capture()?.as_ref().map(|(_, bytes)| bytes.as_slice()))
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

    /// Run `change` over the grants under the book's lock; when it answers `true` beside its value, the book is replaced
    /// with what it left. A lock that cannot be had, a book that does not read, or a write that does not publish is an
    /// error, and nothing past it is claimed. gen3 `_write` (fabd/workclaims.py:209-217): just before the publish the
    /// hold is proven again and the book must still be the one this write read, same file and same bytes; either one
    /// moved is UNKNOWN and nothing is written.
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
            .map_err(|e| match e {
                ReplaceError::NotPublished(e) => format!("claim state was not written ({e})"),
                e @ ReplaceError::PublishedButNotSynced(_) => {
                    format!("claim publication attempted; durability UNKNOWN ({e})")
                }
            })?;
        }
        Ok(value)
    }
}

/// Task-row custody: gen3 fleetd/custody.py's `nouns` revisions and active `custody` leases, kept as one JSON document
/// beneath the state root (`custody.store_file`) and replaced whole under `<file>.lock`, since gen5 vendors no sqlite:
/// `{"nouns": {"row": {ID: REV}, "seat": {NAME: REV}}, "leases": {ROW ID: {"seat": NAME, ...}}}`. Members gen5 does not
/// read ride through every write. A noun's revision is what a custody act compares before it acts (gen3's CAS), so a task
/// write moves its row's revision and its lease holder's, and a reading taken before the write no longer acts.
///
/// Nothing in gen5 adds a noun or a lease yet: the custody reader that projects them and the acts that take a lease are
/// T2's (docs/duty8-tasks.md), so an absent store holds none and a write moves nothing. The override door's fences
/// (crate::actuator's `overrides` table, gen3 fleetd/override.py) ARE read here: `task_write` refuses a fenced
/// seat's write on the row, as gen3's does.
pub struct Store {
    path: PathBuf,
    lock: PathBuf,
    wait: Duration,
    poll: Duration,
}

impl Store {
    pub fn open(root: &Path, settings: &Settings) -> Store {
        Store {
            path: root.join(&settings.custody_store_file),
            lock: root.join(format!("{}.lock", settings.custody_store_file)),
            wait: settings.ledger.lock_wait,
            poll: settings.ledger.lock_poll,
        }
    }

    /// gen3 `Custody.task_write`: `write` runs under the store's lock (custody, then the record: gen3's lock order). A
    /// claim is refused while another seat holds the row's lease. When `write` answers that it wrote, the row's revision
    /// and its lease holder's move; a refusal, or an ask that already held, moves neither.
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
        let mut doc = self.read().map_err(|e| format!("{e}; nothing was written"))?;
        // Keep the exact before/after witness intact between durable preparation and settlement, even after a crash.
        if crate::actuator::prepared_on(&doc, row_id)?.is_some() {
            return Err(format!("{row_id}: UNKNOWN: a prepared force needs recovery before another write"));
        }
        // gen3 task_write's first fence: a seat an override force-moved off the row writes nothing more on it until
        // the row moves again or the override is undone (fleetd/override.py, custody.py `_fence_of`).
        check_fence(&doc, row_id, seat)?;
        let holder = doc["leases"].get(row_id).and_then(|l| l["seat"].as_str()).map(str::to_owned);
        if let Some(holder) = holder.as_deref().filter(|h| verb == "claim" && *h != seat) {
            return Err(format!("row already has active custody with {holder} (--force --reason TEXT takes it)"));
        }
        let (value, wrote) = write()?;
        if !wrote {
            return Ok(value);
        }
        let mut moved = bump(&mut doc, "row", row_id);
        if let Some(holder) = &holder {
            moved |= bump(&mut doc, "seat", holder);
        }
        if let Some(owner) = new_holder {
            moved |= crate::actuator::Actuator::moved_in(&mut doc, row_id, owner);
        }
        if moved {
            let mut bytes = fleetd_infra::json::encode(&doc).map_err(|e| e.to_string())?;
            bytes.push(b'\n');
            replace_atomic(&self.path, &bytes, ReplaceOptions { mode: 0o600 }).map_err(|e| {
                format!("{} was written, but its custody revision did not move ({e}); a custody reading taken before it may still act", repr(row_id))
            })?;
        }
        Ok(value)
    }

    /// The store document as one unlocked read sees it — no lock, no write; for fingerprints, digests and lease
    /// lookups that must never wait on or mutate the book.
    pub(crate) fn doc(&self) -> Result<Value, String> {
        self.read()
    }

    /// Run `change` over the whole store document under the store's lock; when it answers `true` beside its value,
    /// the document is replaced with what it left. This is the custody actuator's transaction (gen3 custody.py's
    /// `with self.db:` blocks): every act, refresh and outbox step is one `change`, so a refusal anywhere rolls the
    /// whole fold back and a committed act is durable before its answer returns.
    pub(crate) fn change<T, E: From<String>>(
        &self,
        change: impl FnOnce(&mut Value) -> Result<(T, bool), E>,
    ) -> Result<T, E> {
        let _held = LockGuard::exclusive_until(&self.lock, lock_deadline(self.wait), self.poll)
            .map_err(|e| format!("the custody store's lock was not had ({e}); nothing was written"))?;
        let mut doc = self.read().map_err(|e| format!("{e}; nothing was written"))?;
        let (value, write) = change(&mut doc)?;
        if write {
            let mut bytes = fleetd_infra::json::encode(&doc).map_err(|e| e.to_string())?;
            bytes.push(b'\n');
            replace_atomic(&self.path, &bytes, ReplaceOptions { mode: 0o600 }).map_err(|e| {
                format!("{} was written inside the act, but its publication failed ({e})", self.path.display())
            })?;
        }
        Ok(value)
    }

    /// The store as one object with its two tables. An absent store is an empty one; one that does not read, or whose
    /// revisions are not counts or whose leases name no seat, is UNKNOWN.
    fn read(&self) -> Result<Value, String> {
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

/// gen3 `Custody._bump`: a held noun's revision moves by one; a noun the store does not hold has none to move.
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
        let dir = std::env::temp_dir().join(format!("gen5-custody-{tag}-{}-{nanos}", std::process::id()));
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

    /// gen3 `_write` publishes only over the book it read (fabd/workclaims.py:209-217): a book replaced (a new inode) or
    /// rewritten in place between the read and the publish is left as the other writer left it, and the write is UNKNOWN.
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

    /// gen3 re-proves its hold before it publishes (`validate`): a lock pair split after the hold is no exclusion, so the
    /// write is refused.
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

    /// Both lock names moved together onto one fresh inode after the hold: they agree with each other but not with the
    /// held descriptor, so the hold is gone and the write is refused (gen3 `validate`/`_legacy_lock` bind both names to
    /// the held fd, fabd/workclaims.py:139-150). An lstat of one name against the other would pass this swap.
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

    /// gen3's reader keeps no grant without `exp_mono` (fleetd/workread_claims.py `_sweep`), so a monotonic clock that
    /// does not read fails the write closed: nothing is written, not a row without it.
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

    /// A clock reading that is no finite, non-negative count of seconds (NaN, an infinity, a negative) is refused before
    /// it becomes an end: `Value::from` would write it as JSON null, which gen3's `_claims_decode` and gen5's own reader
    /// refuse for the WHOLE book. RED before: the write published a null `exp_mono`.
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

    #[test]
    fn a_wall_clock_end_reads_back_to_the_bit() {
        // Every write re-encodes the grants it does not own, so a parse that is not exact moves another seat's end.
        let mut rows = Map::new();
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        for i in 0..20_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let end = 1.7e9 + (x % 100_000_000) as f64 / 997.0;
            rows.insert(
                format!("path:proj:{i}"),
                serde_json::json!({"exp_wall": end}),
            );
        }
        let bytes = fleetd_infra::json::encode(&rows).unwrap();
        let back: Map<String, Value> = fleetd_infra::json::decode(&bytes).unwrap();
        let drifted = rows
            .iter()
            .filter(|(k, v)| {
                v["exp_wall"].as_f64().map(f64::to_bits)
                    != back[*k]["exp_wall"].as_f64().map(f64::to_bits)
            })
            .count();
        assert_eq!(
            drifted,
            0,
            "{drifted} of {} ends moved on a read and write",
            rows.len()
        );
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
        let mut stamp = || record.locked(|r| crate::landstamp::record_stamp(
            r, "task/1", "landed", serde_json::json!({"sha":"test"}), "other", 1.0,
        ));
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
        let prepare = |current: &Value| a.force("task/1", "next", &ask, Some("prev"), None, "claim", None,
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
}
