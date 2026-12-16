//! A file this process just wrote, kept whole so a same-process reader answers from memory instead of
//! re-reading and re-parsing it (gate-2 row 556f1e52d23f: `hubcost.book_entries` re-read and re-parsed the
//! 1.61 MB `hub-cost-book.json` on nearly every call because the resident look clock rewrites it every
//! `bones.snapshot_publish_s` with a fresh `published_at`, and the stat-keyed read cache missed every
//! tick).
//!
//! THE STAMP IS THE POST-WRITE STAT, not the content: [`note`] runs right after the write lands and
//! records the file's [`fleetd_infra::tail::StatKey`] beside the doc. [`doc`] re-stats the path and
//! serves the held doc only while the key still matches — the bytes on disk are then provably the ones
//! the doc was built from. Any other writer (another process's publish, a test's `fs::write`, a delete)
//! moves dev/ino/size/mtime/ctime and the reader falls back to the file, so a stale answer is never
//! served as fresh and invalidation is the same stat the read cache already paid for.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use fleetd_infra::heap::{peek, HeapSize, Reading, Skip};
use fleetd_infra::tail::StatKey;
use serde_json::Value;

/// Distinct published paths one process remembers; past it the path-ordered oldest goes (a miss only
/// costs the reader its usual file read).
const PUBLISHED_MAX: usize = 32;

struct Entry {
    sig: StatKey,
    doc: Arc<Value>,
}

impl HeapSize for Entry {
    fn heap_bytes(&self) -> usize {
        self.doc.heap_bytes()
    }
}

struct BookEntry {
    sig: StatKey,
    published_at: AtomicU64,
    book: Arc<RwLock<crate::hubcost::book::Book>>,
}

static DOCS: OnceLock<Mutex<BTreeMap<PathBuf, Entry>>> = OnceLock::new();
static BOOKS: OnceLock<Mutex<BTreeMap<PathBuf, BookEntry>>> = OnceLock::new();

/// The one lock every writer of a [`note`]d file holds across its write AND [`note`], in that order
/// (capacity_hubcost.rs `merge_cap_snapshot`/`publish_rulehost_snapshots`, hubcost.rs `publish_book`,
/// book.rs `publish_batched_with_hook`). Without it two writers can land write A, write B, note B,
/// note A — A's doc stamped with the stat of B's bytes, served as B's content until the next write
/// (row 615689b3c6f9). The stat cannot come from the staged temp file instead:
/// [`StatKey`] carries ctime, which the rename itself moves.
static WRITE: Mutex<()> = Mutex::new(());

/// Hold across a noted file's write and its [`note`] / [`note_book`]. A leaf lock: [`note`] and
/// [`note_book`] take only [`DOCS`] and [`BOOKS`] one at a time, so the order never reverses.
pub(crate) fn write_guard() -> std::sync::MutexGuard<'static, ()> {
    WRITE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Record `doc` as the content now at `path`, stamped by the stat taken AFTER the write. A stat that
/// fails records nothing: the reader then takes the file path as before. Callers hold
/// [`write_guard`] across the write and this call.
pub(crate) fn note(path: &Path, doc: Value) {
    let Ok(Some(sig)) = fleetd_infra::tail::stat_key(path) else {
        return;
    };
    if let Some(books) = BOOKS.get() {
        books.lock().unwrap_or_else(|e| e.into_inner()).remove(path);
    }
    let docs = DOCS.get_or_init(|| Mutex::new(BTreeMap::new()));
    let mut held = docs.lock().unwrap_or_else(|e| e.into_inner());
    if held.len() >= PUBLISHED_MAX && !held.contains_key(path) {
        if let Some(oldest) = held.keys().next().cloned() {
            held.remove(&oldest);
        }
    }
    held.insert(path.to_path_buf(), Entry { sig, doc: Arc::new(doc) });
}

/// Record `book` as the live in-process backing of the v1 book just written to `path`, stamped by
/// the post-write stat and `published_at`. Returns the recorded [`StatKey`] on success. Callers
/// hold [`write_guard`] across the write and this call.
pub(crate) fn note_book(
    path: &Path,
    published_at: f64,
    book: Arc<RwLock<crate::hubcost::book::Book>>,
) -> Option<StatKey> {
    let sig = fleetd_infra::tail::stat_key(path).ok()??;
    if let Some(docs) = DOCS.get() {
        docs.lock().unwrap_or_else(|e| e.into_inner()).remove(path);
    }
    let books = BOOKS.get_or_init(|| Mutex::new(BTreeMap::new()));
    let mut held = books.lock().unwrap_or_else(|e| e.into_inner());
    if held.len() >= PUBLISHED_MAX && !held.contains_key(path) {
        if let Some(oldest) = held.keys().next().cloned() {
            held.remove(&oldest);
        }
    }
    held.insert(
        path.to_path_buf(),
        BookEntry { sig, published_at: AtomicU64::new(published_at.to_bits()), book },
    );
    Some(sig)
}

/// Quiet-tick fast path: refresh `published_at` in place when `path`'s on-disk `sig` still matches
/// the recorded `BookEntry` for the same `Arc<RwLock<Book>>`, or re-insert if evicted. Callers
/// hold [`write_guard`].
pub(crate) fn refresh_book_at(
    path: &Path,
    sig: StatKey,
    published_at: f64,
    book: Arc<RwLock<crate::hubcost::book::Book>>,
) {
    if let Some(docs) = DOCS.get() {
        docs.lock().unwrap_or_else(|e| e.into_inner()).remove(path);
    }
    let books = BOOKS.get_or_init(|| Mutex::new(BTreeMap::new()));
    let mut held = books.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = held.get_mut(path) {
        if entry.sig == sig && Arc::ptr_eq(&entry.book, &book) {
            entry.published_at.store(published_at.to_bits(), Ordering::Release);
            return;
        }
    }
    if held.len() >= PUBLISHED_MAX && !held.contains_key(path) {
        if let Some(oldest) = held.keys().next().cloned() {
            held.remove(&oldest);
        }
    }
    held.insert(
        path.to_path_buf(),
        BookEntry { sig, published_at: AtomicU64::new(published_at.to_bits()), book },
    );
}

/// The doc this process last published at `path`, while the file's stat still matches the post-write
/// stamp; `None` on any mismatch, absence, or stat error — the caller then reads the file itself.
pub(crate) fn doc(path: &Path) -> Option<Arc<Value>> {
    doc_at(path, fleetd_infra::tail::stat_key(path).ok()??)
}

/// [`doc`] for a caller that already holds the path's current [`StatKey`].
pub(crate) fn doc_at(path: &Path, sig: StatKey) -> Option<Arc<Value>> {
    let held = DOCS.get()?.lock().unwrap_or_else(|e| e.into_inner());
    held.get(path)
        .filter(|e| e.sig == sig)
        .map(|e| Arc::clone(&e.doc))
}

/// The live book this process last published at `path`, together with its `published_at` timestamp,
/// while the file's stat still matches `sig`.
pub(crate) fn book_at(
    path: &Path,
    sig: StatKey,
) -> Option<(f64, Arc<RwLock<crate::hubcost::book::Book>>)> {
    let held = BOOKS.get()?.lock().unwrap_or_else(|e| e.into_inner());
    held.get(path)
        .filter(|e| e.sig == sig)
        .map(|e| (f64::from_bits(e.published_at.load(Ordering::Acquire)), Arc::clone(&e.book)))
}

/// Whether this process currently tracks `path` in either [`BOOKS`] or [`DOCS`].
pub(crate) fn tracks_path(path: &Path) -> bool {
    if BOOKS
        .get()
        .is_some_and(|m| m.lock().unwrap_or_else(|e| e.into_inner()).contains_key(path))
    {
        return true;
    }
    DOCS.get()
        .is_some_and(|m| m.lock().unwrap_or_else(|e| e.into_inner()).contains_key(path))
}

/// Non-blocking snapshot of every tracked book handle for the heap census.
pub(crate) fn books_snapshot() -> Result<Vec<Arc<RwLock<crate::hubcost::book::Book>>>, Skip> {
    let Some(books) = BOOKS.get() else {
        return Ok(Vec::new());
    };
    let held = peek(books)?;
    Ok(held.values().map(|e| Arc::clone(&e.book)).collect())
}

/// Heap census reading for [`DOCS`] (`hooks.published.docs`).
/// [`BOOKS`] holds shared `Arc<RwLock<Book>>` handles counted once under `hooks.hubcost.book`.
pub(crate) fn census() -> Vec<Reading> {
    let reading = Reading::new("hooks.published.docs", "published.rs:DOCS", "PUBLISHED_MAX")
        .bound(PUBLISHED_MAX);
    let Some(docs) = DOCS.get() else {
        return vec![reading.entries(0).bytes(0)];
    };
    vec![reading.read(docs, |r, held| r.of(held.len(), held))]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_noted_doc_answers_until_the_file_moves() {
        let dir = std::env::temp_dir().join(format!("published-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("snap.json");
        let first = serde_json::json!({"v": 1, "published_at": 1.0, "rows": {"a": [1, 2]}});
        std::fs::write(&path, serde_json::to_vec(&first).unwrap()).unwrap();
        note(&path, first.clone());
        assert_eq!(doc(&path).as_deref(), Some(&first));

        // A rewrite this process did not note moves the stamp: the held doc must not answer.
        let other = serde_json::json!({"v": 1, "published_at": 2.0, "rows": {}});
        std::fs::write(&path, serde_json::to_vec(&other).unwrap()).unwrap();
        assert_eq!(doc(&path), None);

        // Noting the new content re-arms the hand-off.
        note(&path, other.clone());
        assert_eq!(doc(&path).as_deref(), Some(&other));

        std::fs::remove_file(&path).unwrap();
        assert_eq!(doc(&path), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
