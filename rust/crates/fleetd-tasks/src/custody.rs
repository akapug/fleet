//! The custody book: who holds which lease, until when.

use crate::settings::Settings;
use crate::text::repr;

pub use crate::actuator::Actuator;
use fleetd_infra::fs::{replace_atomic, replace_atomic_checked, LockGuard, ReplaceError, ReplaceOptions};
use serde_json::{Map, Value};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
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

pub struct Book {
    path: PathBuf,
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

type StoreStamp = (u64, u64, u64, i64, i64, i64, i64);

fn stamp_of(meta: &std::fs::Metadata) -> StoreStamp {
    (
        meta.dev(),
        meta.ino(),
        meta.size(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec(),
    )
}

fn regular_stamp(path: &Path) -> Option<StoreStamp> {
    std::fs::symlink_metadata(path)
        .ok()
        .filter(std::fs::Metadata::is_file)
        .map(|m| stamp_of(&m))
}

fn empty_store_doc() -> Value {
    let mut doc = Map::new();
    doc.insert("nouns".into(), Value::Object(Map::new()));
    doc.insert("leases".into(), Value::Object(Map::new()));
    Value::Object(doc)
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

pub struct Store {
    path: PathBuf,
    lock: PathBuf,
    wait: Duration,
    poll: Duration,
    /// Stat-keyed metadata summary (omits `bodies`) so repeated read-only custody queries on an
    /// unchanged store avoid re-reading and strict-parsing the entire multi-MiB document.
    summary: Mutex<Option<(StoreStamp, Arc<Value>)>>,
}

impl Store {
    pub fn open(root: &Path, settings: &Settings) -> Store {
        Store {
            path: root.join(&settings.custody_store_file),
            lock: root.join(format!("{}.lock", settings.custody_store_file)),
            wait: settings.ledger.lock_wait,
            poll: settings.ledger.lock_poll,
            summary: Mutex::new(None),
        }
    }

    fn clear_summary(&self) {
        *self.summary.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn cache_after_write(&self, doc: &Value) {
        let next = regular_stamp(&self.path).map(|stamp| (stamp, strip_bodies(doc)));
        *self.summary.lock().unwrap_or_else(|e| e.into_inner()) = next;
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
        let mut doc = self.read().map_err(|e| format!("{e}; nothing was written"))?;
        // Keep the exact before/after witness intact between durable preparation and settlement, even after a crash.
        if crate::actuator::prepared_on(&doc, row_id)?.is_some() {
            return Err(format!("{row_id}: UNKNOWN: a prepared force needs recovery before another write"));
        }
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
            if let Err(e) = replace_atomic(&self.path, &bytes, ReplaceOptions { mode: 0o600 }) {
                self.clear_summary();
                return Err(format!(
                    "{} was written, but its custody revision did not move ({e}); a custody reading taken before it may still act",
                    repr(row_id)
                ));
            }
            self.cache_after_write(&doc);
        }
        Ok(value)
    }

    /// The store document as one unlocked read sees it — no lock, no write; for callers that need `bodies`. Inside a
    /// pass ([`pass_scope`]) this is the pass's one document, refreshed by every change the pass makes under the lock.
    pub(crate) fn doc(&self) -> Result<Value, String> {
        if let Some(Some(hit)) = in_pass(&self.path, |p| p.doc.clone()) {
            return Ok(hit);
        }
        let got = self.read();
        if let Ok(doc) = &got {
            in_pass(&self.path, |p| p.doc = Some(doc.clone()));
        }
        got
    }

    /// The store's file, for the pass scope keyed on it.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Unlocked stat-keyed metadata summary of the store document (omits `bodies`, ~99% of the hub
    /// file): serves fingerprints, pending-effect scans, digests, lease lookups, and propose-mode
    /// replays with zero disk reads when the regular file's identity has not moved, while failing
    /// closed on symlinks, unreadable files, or corrupt JSON.
    pub(crate) fn doc_summary(&self) -> Result<Arc<Value>, String> {
        match std::fs::symlink_metadata(&self.path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.clear_summary();
                Ok(Arc::new(empty_store_doc()))
            }
            Ok(meta) if meta.is_file() => {
                let stamp = stamp_of(&meta);
                {
                    let held = self.summary.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some((cached, doc)) = held.as_ref() {
                        if *cached == stamp {
                            return Ok(Arc::clone(doc));
                        }
                    }
                }
                let doc = self.read()?;
                let summary = strip_bodies(&doc);
                let next = (regular_stamp(&self.path) == Some(stamp))
                    .then(|| (stamp, Arc::clone(&summary)));
                *self.summary.lock().unwrap_or_else(|e| e.into_inner()) = next;
                Ok(summary)
            }
            _ => {
                self.clear_summary();
                self.read().map(|doc| strip_bodies(&doc))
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
        let mut doc = self.read().map_err(|e| format!("{e}; nothing was written"))?;
        let (value, write) = match change(&mut doc) {
            Ok(got) => got,
            Err(e) => {
                in_pass(&self.path, |p| p.doc = None);
                return Err(e);
            }
        };
        if write {
            let mut bytes = fleetd_infra::json::encode(&doc).map_err(|e| e.to_string())?;
            bytes.push(b'\n');
            if let Err(e) = replace_atomic(&self.path, &bytes, ReplaceOptions { mode: 0o600 }) {
                in_pass(&self.path, |p| p.doc = None);
                self.clear_summary();
                return Err(E::from(format!(
                    "{} was written inside the act, but its publication failed ({e})",
                    self.path.display()
                )));
            }
            self.cache_after_write(&doc);
        }
        // The pass's next read answers what this change left under the lock: the published document, or the one it
        // read when it answered that nothing needed writing.
        in_pass(&self.path, |p| p.doc = Some(doc));
        Ok(value)
    }

    /// The store as one object with its two tables. An absent store is an empty one; one that does not read, or whose
    /// revisions are not counts or whose leases name no seat, is UNKNOWN.
    fn read(&self) -> Result<Value, String> {
        #[cfg(any(test, feature = "test-support"))]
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
    pub(crate) doc: Option<Value>,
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

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// How many times this thread took the custody store document. A thread-local, not a static: the crate's tests
    /// run many to a process, each on its own thread, so a count read here is only ever the caller's own reads.
    static STORE_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many times this thread has read the custody store document, for a test's read-count tooth. Compiled only for
/// test builds, and crate-private on purpose: the teeth that read it are the crate's own unit tests (`cfg(test)`), so
/// no integration binary may import it and no `pub` root has to reach it.
#[cfg(any(test, feature = "test-support"))]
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
        let dir = std::env::temp_dir().join(format!("current-custody-{tag}-{}-{nanos}", std::process::id()));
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

    /// A write inside a pass refreshes the summary cache (`cache_after_write`) rather than invalidating it: the
    /// next summary read answers what the write left, with no second disk read of the store. RED when the write
    /// only clears the summary: the read after it takes the document again.
    #[test]
    fn a_write_inside_a_pass_refreshes_the_summary_without_a_reread() {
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
}
