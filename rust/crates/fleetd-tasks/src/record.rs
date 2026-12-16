//! The task record: gen3's follow.jsonl (fleetd/follow.py), one append-only file in which every write appends the whole
//! record, so the last row per id is the record and every row is its history. Rows are kept as their own JSON objects,
//! so a field this crate does not model rides through every rewrite unchanged (DECISIONS.md: unknown fields round-trip).
//! The bytes are the ledger's (`ledger`: gen3's writer lock and causal chain); the fold is this module's, and is kept, so
//! each call folds only the rows appended since the last one. Every append moves gen3's follow fence and every read
//! proves it (`fence`: `<ledger>.custody.json`), so the record gen5 leaves is one gen3 reads after a rollback.

use crate::fence::{self, Doc, Fence, Point};
pub use crate::ledger::Row;
use crate::ledger::{Fault, Ledger};
use crate::settings::Settings;
use fleetd_infra::crypto::Sha256Running;
use fleetd_infra::fs::open_no_follow;
use fleetd_infra::peer::effective_uid as euid;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

pub const STATES: [&str; 7] = ["open", "active", "late", "met", "done", "abandoned", "orphaned"];
pub const CLOSED: [&str; 2] = ["done", "abandoned"];

/// A string member of a row, or "".
pub fn s<'a>(row: &'a Row, key: &str) -> &'a str { row.get(key).and_then(Value::as_str).unwrap_or("") }

/// A number member of a row.
pub fn f(row: &Row, key: &str) -> Option<f64> { row.get(key).and_then(Value::as_f64) }

pub fn closed(row: &Row) -> bool { CLOSED.contains(&s(row, "state")) }

/// What a write expects of the record it replaces: none (a new id), or exactly this row.
pub enum Expect<'a> { Absent, Row(&'a Row) }

/// Compact byte-offset index for one history row in the append-only ledger (zero heap strings).
#[derive(Clone, Copy, Debug)]
struct HistorySlot { offset: u64, at: f64, len: u32 }

/// The estimated heap bytes one retained history slot accounts for in `Fold::history_bytes` (its
/// `HistorySlot`; the VecDeque's capacity slack is estimate tolerance — the census's `HeapSize` walk
/// reports the allocator's figure).
const HISTORY_SLOT_BYTES: usize = std::mem::size_of::<HistorySlot>();
/// Per history-map entry: one `(String, VecDeque<HistorySlot>)` slot and its control byte, the same
/// shape `heap::table_bytes` charges a hash table; the key string's own heap is counted beside it.
const HISTORY_ENTRY_BYTES: usize = std::mem::size_of::<(String, VecDeque<HistorySlot>)>() + 1;
/// Per `history_fronts` entry: a B-tree node's share of one `(u64, String)` pair (about seven entries a node).
const HISTORY_FRONT_BYTES: usize = 64;
/// Per `history_evicted` entry: one `String` slot and its control byte, matching `heap::table_bytes` for a `HashSet`;
/// the evicted id string's own heap is counted beside it.
const HISTORY_EVICTED_BYTES: usize = std::mem::size_of::<String>() + 1;

/// What bounds the fold's history index in its census reading: the two settings `bound_history` enforces.
pub(crate) const HISTORY_CENSUS_BOUND: &str = "tasks.record_history_max_rows/tasks.record_history_max_bytes";

#[derive(Default)]
struct Fold {
    records: HashMap<String, Row>,
    /// Latest-first is never evicted; history slots are (oldest first per id), bounded by
    /// `tasks.record_history_max_rows`/`_max_bytes` — `bound_history` evicts oldest-offset first.
    history: HashMap<String, VecDeque<HistorySlot>>,
    /// The ids any row of which carried the door's claim record (`placed`): the rows the placement book follows.
    placed: HashSet<String>,
    /// Each row's claim clock (gen3 taskrows.claim_epoch folded over the record): the `at` of the row that put it in
    /// progress under its owner, kept until a later such row moves it.
    claimed_at: HashMap<String, f64>,
    /// gen3 `_fold`'s `reports`: each producer report's replay key, to the id it named and the request it carried.
    reports: HashMap<String, (String, String)>,
    /// Ids whose history index lost slots to the record history bounds: their history can never be answered
    /// whole again, so `history`/`history_between` refuse them by name rather than serve a short one.
    history_evicted: HashSet<String>,
    /// The oldest retained slot of each id with history, keyed by its ledger offset: `bound_history`'s
    /// global oldest-first eviction order (offsets are unique — one row, one byte range).
    history_fronts: BTreeMap<u64, String>,
    /// Retained history slots across every id, and the estimated heap bytes of the whole history index
    /// (`bound_history`'s two running totals, so enforcement is O(log ids) per evicted slot, not a re-walk).
    history_slots: usize,
    history_bytes: usize,
    unread: u64,
}

pub struct Record {
    /// The settings as they read at this call (`Tasks::with_record` hands each call the settings that read then).
    pub settings: Settings,
    root: PathBuf,
    ledger: Ledger,
    /// gen3's follow fence beside the ledger (crate::fence).
    fence: Fence,
    /// Identity (dev, ino, size, mtime_ns, ctime_ns) the last successful proved() accepted.
    /// None on a cold open, so the first read rehashes, as gen3's proved_key does.
    proved_id: Option<[i64; 5]>,
    fold: Fold,
    /// Moves on every read that folded a row or started over: what a view derived from the record is kept against.
    generation: u64,
}

impl Record {
    /// The record under `root`: folded, and its chain verified cold, as gen3 opens it. A chain that does not verify is
    /// an UNKNOWN record, never an empty one.
    pub fn open(root: &Path, settings: Settings) -> Result<Record, String> {
        let path = root.join(&settings.ledger_file);
        let ledger = Ledger::open(path.clone(), settings.ledger).map_err(|f| said(&path, f))?;
        let mut record = Record {
            root: root.to_path_buf(), fence: Fence::of(&path)?, proved_id: None, ledger, settings,
            fold: Fold::default(), generation: 0,
        };
        record.refresh()?;
        Ok(record)
    }

    pub fn path(&self) -> &Path { self.ledger.path() }

    /// Run on under the settings that read now, as gen3's Follow reads each setting at its use (`self.setting(key)`): an
    /// edit to settings.json reaches the next write and verb, never only the next restart. The ledger file stays the one
    /// the record was opened on, as gen3's `Follow.path` is fixed at construction.
    pub fn reread(&mut self, mut settings: Settings) {
        settings.ledger_file = std::mem::take(&mut self.settings.ledger_file);
        self.ledger.set_bounds(settings.ledger);
        self.settings = settings;
        self.bound_history();
    }

    /// The record's generation: equal across two reads only when nothing was folded between them.
    pub fn generation(&self) -> u64 { self.generation }

    /// The state root the record lives beneath.
    pub fn root(&self) -> &Path { &self.root }

    fn fault(&self, f: Fault) -> String { said(self.ledger.path(), f) }

    /// Fold what was appended since the last read. A replaced or shortened file is folded again from its start. gen3
    /// `_state_locked` (fleetd/follow.py:975-1017): a record its fence does not cover is refused whole, never folded.
    pub fn refresh(&mut self) -> Result<(), String> {
        let custody = self.fence.read()?;
        let key = custody.as_ref().map(|doc| self.covered(doc)).transpose()?;
        self.fold_tail()?;
        match (&custody, key) {
            (Some(doc), Some(key)) => self.proved(doc, key),
            _ if self.fold.records.values().any(|r| r.get("criteria_goal").is_some_and(crate::verbs::truthy)) => {
                Err("criteria task has no provable retained custody cursor".into())
            }
            _ => Ok(()),
        }
    }

    /// gen3 `_state_locked` before its fold: a pending intent, a record longer or shorter than the fence, or another file
    /// than the one it fenced refuses, naming the cursor an operator reconciles. -> the record's (dev, ino, size).
    fn covered(&self, doc: &Doc) -> Result<(u64, u64, u64), String> {
        if doc.pending.is_some() {
            return Err(format!("native custody pending; an admitted seats.manage operator must run fab goal reconcile --cursor {}", doc.token()));
        }
        let Some(key) = meta_key(self.ledger.path()).filter(|k| k.2 == doc.after.offset) else {
            return Err(reconcile_err("native task source lost retained events or has an unfenced suffix", doc));
        };
        if [key.0 as i64, key.1 as i64] != doc.after.identity[..2] {
            return Err(reconcile_err("native task source lost retained events: the ledger was replaced (device or inode moved)", doc));
        }
        Ok(key)
    }

    /// gen3 `_state_locked` after its fold: the same file and fence as before it, and the fold ends where the fence does,
    /// on the bytes it hashed, with no row unread.
    fn proved(&mut self, doc: &Doc, key: (u64, u64, u64)) -> Result<(), String> {
        // follow.py:1043-1053. The fold's in-memory digest covers the bytes it read. A same-inode,
        // same-length rewrite never reaches read(), so a warm reader proves the record again when the 5-tuple moves:
        // through the causal chain when every byte past the cold-verified prefix is a sealed append (gen3
        // `ledgerfile.sealed`, here `Ledger::witness`, which hashes only the appended segments), and by rehashing the
        // whole fenced prefix only when the chain does not witness them. Rehashing on every move read the hub's 223 MB
        // follow.jsonl once per refresh per open record after every task write (12-07).
        let id = meta_id(self.ledger.path());
        if id != self.proved_id && !self.ledger.witness().unwrap_or(false) && prefix_sha(self.ledger.path(), doc.after.offset)? != doc.after.sha256 {
            return Err(reconcile_err("native task source lost retained events: the ledger was rewritten (its prefix reads other bytes)", doc));
        }
        if meta_key(self.ledger.path()) != Some(key) || self.fence.read()?.as_ref() != Some(doc) {
            return Err("native task source changed during read".into());
        }
        if self.fold.unread > 0 || self.ledger.offset() != doc.after.offset || self.ledger.digest_hex() != doc.after.sha256 {
            return Err("native task source is corrupt, incomplete or rewritten".into());
        }
        self.proved_id = id;
        Ok(())
    }

    fn fold_tail(&mut self) -> Result<(), String> {
        let tail = self.ledger.read().map_err(|f| self.fault(f))?;
        if tail.reset { self.fold = Fold::default(); }
        if tail.reset || !tail.rows.is_empty() { self.generation += 1; }
        for ((row, offset), size) in tail.rows.into_iter().zip(tail.offsets).zip(tail.sizes) {
            match row {
                Some(row) => self.fold_row(row, offset, size),
                None => self.fold.unread += 1,
            }
        }
        Ok(())
    }

    /// gen3 `_fold`: a row that is no task or goal record by its own id is counted unread, never folded.
    fn fold_row(&mut self, row: Row, offset: u64, size: usize) {
        let Some(id) = row.get("id").and_then(Value::as_str).map(str::to_owned) else { self.fold.unread += 1; return };
        if !["task", "goal"].contains(&s(&row, "kind")) || !STATES.contains(&s(&row, "state")) { self.fold.unread += 1; return }
        if matches!(s(&row, "ev"), "report-add" | "report-count") {
            // gen3 _fold: a report row with no key, or a request that is no sha256 hex, is unread, never folded.
            let event = row.get("report_event");
            let key = event.and_then(|e| e.get("key")).and_then(Value::as_str);
            let request = event.and_then(|e| e.get("request")).and_then(Value::as_str)
                .filter(|r| r.len() == 64 && r.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
            let (Some(key), Some(request)) = (key, request) else { self.fold.unread += 1; return };
            self.fold.reports.insert(key.to_owned(), (id.clone(), request.to_owned()));
        }
        // The history index is bounded (tasks.record_history_max_rows/_bytes): once an id has been
        // evicted, `history()`/`history_between()` permanently refuse it, so subsequent rows on it skip
        // the history index completely rather than accumulating dead slots that starve healthy ids. The
        // `records` map below is untouched (latest row per id is required, never evicted).
        if !self.fold.history_evicted.contains(&id) {
            let slot = HistorySlot { offset, at: f(&row, "at").unwrap_or(f64::NAN), len: u32::try_from(size).unwrap_or(u32::MAX) };
            if let Some(slots) = self.fold.history.get_mut(&id) {
                slots.push_back(slot);
                self.fold.history_slots += 1;
                self.fold.history_bytes += HISTORY_SLOT_BYTES;
            } else {
                let key = id.clone();
                let front_id = id.clone();
                let added = HISTORY_SLOT_BYTES + key.capacity() + HISTORY_ENTRY_BYTES + HISTORY_FRONT_BYTES + front_id.capacity();
                let mut slots = VecDeque::with_capacity(1);
                slots.push_back(slot);
                self.fold.history.insert(key, slots);
                self.fold.history_fronts.insert(slot.offset, front_id);
                self.fold.history_slots += 1;
                self.fold.history_bytes += added;
            }
            self.bound_history();
        }
        if row.get("placed").is_some_and(Value::is_object) { self.fold.placed.insert(id.clone()); }
        if let Some(at) = claim_epoch(&row, self.fold.records.get(&id)) { self.fold.claimed_at.insert(id.clone(), at); }
        self.fold.records.insert(id, row);
    }

    /// Evict the oldest-offset history ids until the index is back under both bounds
    /// (`tasks.record_history_max_rows` slots, `tasks.record_history_max_bytes` estimated heap bytes).
    /// `history_fronts` holds each id's oldest retained slot, so the global oldest is one `pop_first`;
    /// once an id is chosen for eviction, its history can never be answered whole again, so its entire
    /// `VecDeque` is dropped from `history` immediately (releasing all of its dead slots and key/entry
    /// bytes at once) and it joins `history_evicted` (accounting its evicted-id entry bytes).
    fn bound_history(&mut self) {
        while self.fold.history_slots > self.settings.record_history_max_rows
            || self.fold.history_bytes > self.settings.record_history_max_bytes
        {
            let Some((offset, front_id)) = self.fold.history_fronts.pop_first() else { break };
            self.fold.history_bytes = self.fold.history_bytes.saturating_sub(HISTORY_FRONT_BYTES + front_id.capacity());
            if self.fold.history.get(&front_id).and_then(|slots| slots.front()).map(|slot| slot.offset) != Some(offset) {
                // Stale front entry (cannot arise under the one-entry-per-id invariant); skip without double-evicting.
                continue;
            }
            let Some((key, slots)) = self.fold.history.remove_entry(&front_id) else { continue };
            let dropped = slots.len();
            self.fold.history_slots = self.fold.history_slots.saturating_sub(dropped);
            self.fold.history_bytes = self
                .fold
                .history_bytes
                .saturating_sub(dropped.saturating_mul(HISTORY_SLOT_BYTES) + key.capacity() + HISTORY_ENTRY_BYTES);
            let evicted_bytes = HISTORY_EVICTED_BYTES + key.capacity();
            if self.fold.history_evicted.insert(key) {
                self.fold.history_bytes += evicted_bytes;
            }
        }
    }

    /// The refusal an evicted id's history readers answer with: names the bound setting and says the
    /// ledger still retains every row, so the caller knows the history exists, just not through this index.
    fn history_evicted_err(&self, id: &str) -> String {
        format!("{id} history index evicted past tasks.record_history_max_rows or tasks.record_history_max_bytes; the ledger retains every row")
    }

    pub fn get(&self, id: &str) -> Option<&Row> { self.fold.records.get(id) }
    pub fn ids(&self) -> impl Iterator<Item = &String> { self.fold.records.keys() }
    pub fn records(&self) -> impl Iterator<Item = &Row> { self.fold.records.values() }

    /// Complete lines the fold could not place as records (gen3 `FollowFold::unread`): a torn tail or a row that is
    /// no task record by its own id. A reader that must not guess reads this as UNKNOWN, never as an empty ledger.
    pub fn unread(&self) -> u64 { self.fold.unread }

    /// The ids the placement door ever wrote a claim record on, each read at its record now (gen3 bones/places.py
    /// folds a row once any row of it carried `placed`).
    pub fn ever_placed(&self) -> impl Iterator<Item = &String> { self.fold.placed.iter() }

    /// The instant the row was last claimed into progress (gen3 TaskRows.claim_times), or None when no row put it there.
    pub fn claimed_at(&self, id: &str) -> Option<f64> { self.fold.claimed_at.get(id).copied() }

    /// The report a replay key names: (the id it named, the request it carried).
    pub fn report(&self, key: &str) -> Option<(&str, &str)> {
        self.fold.reports.get(key).map(|(id, request)| (id.as_str(), request.as_str()))
    }

    /// The rows `slots` index for `id`, read back from the ledger by byte offset (`ledger::rows_at`, the one id-checked
    /// reader of a line a fold left on disk), each as gen3's history row. A slot that does not read as a whole line
    /// naming `id` (the file was replaced, rewritten or cut under the fold) is an error: a history is never answered
    /// short or wrong in silence.
    fn read_slots(&self, id: &str, slots: &[HistorySlot]) -> Result<Vec<Row>, String> {
        let spans: Vec<(u64, u32)> = slots.iter().map(|slot| (slot.offset, slot.len)).collect();
        let rows = crate::ledger::rows_at(self.ledger.path(), &spans, id)
            .map_err(|why| format!("{id}: history short ({} rows indexed): {why}", slots.len()))?;
        Ok(rows.iter().map(history_row).collect())
    }

    /// The record's history, oldest first, read on demand by byte offset from the ledger. Err: the id's
    /// history index was evicted past the record history bounds (`history_evicted_err` — never a short
    /// history), or a row did not read back as this record's (`read_slots`).
    pub fn history(&self, id: &str) -> Result<Vec<Row>, String> {
        if self.fold.history_evicted.contains(id) { return Err(self.history_evicted_err(id)); }
        match self.fold.history.get(id) {
            None => Ok(Vec::new()),
            Some(slots) => {
                let slots: Vec<HistorySlot> = slots.iter().copied().collect();
                self.read_slots(id, &slots)
            }
        }
    }

    /// History entries for `id` with `since <= at <= until`, filtered via the in-memory `at` index
    /// before touching disk so records with no activity in the window pay zero syscalls. Err as `history`.
    pub fn history_between(&self, id: &str, since: f64, until: f64) -> Result<Vec<Row>, String> {
        if self.fold.history_evicted.contains(id) { return Err(self.history_evicted_err(id)); }
        let Some(slots) = self.fold.history.get(id) else { return Ok(Vec::new()) };
        let matched: Vec<HistorySlot> = slots.iter().copied()
            .filter(|slot| !slot.at.is_nan() && since <= slot.at && slot.at <= until).collect();
        self.read_slots(id, &matched)
    }

    /// Heap bytes owned by the in-memory history index (fixed 24-byte slots + map overhead).
    #[cfg(test)]
    fn history_heap_bytes(&self) -> usize {
        self.fold.history.capacity() * (std::mem::size_of::<(String, VecDeque<HistorySlot>)>() + 1)
            + self
                .fold
                .history
                .iter()
                .map(|(k, v)| k.capacity() + v.capacity() * std::mem::size_of::<HistorySlot>())
                .sum::<usize>()
    }

    /// Every record, oldest first (gen3 Follow.items): open ones, or every one with `include_closed`.
    pub fn items(&self, include_closed: bool) -> Vec<&Row> { self.items_where(|r| include_closed || !closed(r)) }

    /// The records `keep` passes, in `items`' order: the filter runs before the sort, so a reader that wants a few rows
    /// of a mostly closed record never sorts or copies the rest.
    pub fn items_where(&self, mut keep: impl FnMut(&Row) -> bool) -> Vec<&Row> {
        let mut out: Vec<&Row> = self.fold.records.values().filter(|r| keep(r)).collect();
        out.sort_by(|a, b| f(a, "created").unwrap_or(0.0).total_cmp(&f(b, "created").unwrap_or(0.0)).then_with(|| s(a, "id").cmp(s(b, "id"))));
        out
    }

    /// Run `write` under the record's writer lock, with the fold caught up first. Gen3: a lock that can't be had is
    /// "unwritable", and nothing proceeds. Reports any single hold stretch past `fleetd.identity_scope_hold_budget_ms`
    /// on stderr (gen3 55d7c3c40b9d `seatauth._said_hold`), once the lock is released.
    pub fn locked<T>(&mut self, write: impl FnOnce(&mut Record) -> Result<T, String>) -> Result<T, String> {
        self.locked_to(&mut std::io::stderr(), write)
    }

    /// [`Record::locked`], its hold warning written to `sink` after the lock is released: a slow sink holds no writer, and
    /// one that will not take the line never changes the answer (gen3 02c39651182b).
    pub fn locked_to<T>(&mut self, sink: &mut impl Write, write: impl FnOnce(&mut Record) -> Result<T, String>) -> Result<T, String> {
        let held = self.writer_guard()?;
        let (began, budget_ms) = (std::time::Instant::now(), self.settings.identity_scope_hold_budget_ms);
        let out = self.refresh().and_then(|()| write(self));
        let stretch = began.elapsed();
        drop(held);
        let held_ms = stretch.as_millis() as u64;
        if held_ms >= 100 && held_ms > budget_ms {
            let _ = writeln!(
                sink,
                "fleetd: the task record writer lock was held {:.1}s in one stretch (budget fleetd.identity_scope_hold_budget_ms={budget_ms}ms); every writer waited on it",
                stretch.as_secs_f64()
            );
        }
        out
    }

    /// Force preparation retains this guard until the store has durably installed the pending receipt.
    pub(crate) fn writer_guard(&self) -> Result<fleetd_infra::fs::LockGuard, String> {
        self.ledger.lock().map_err(|f| self.fault(f))
    }

    /// Append one whole row under the held lock (gen3 `_publish_unlocked`): admitted against the record it expects,
    /// within the line cap, written, synced, sealed and folded.
    pub fn publish(&mut self, mut row: Row, expect: Expect) -> Result<Row, String> {
        let id = s(&row, "id").to_owned();
        let current = self.fold.records.get(&id);
        let admitted = match expect { Expect::Absent => current.is_none(), Expect::Row(expected) => current == Some(expected) };
        if !admitted { return Err(format!("{id} changed under this write; read it again")); }
        // Some writers (producer reports, placement, stamps, goals and the helper pool) only take the ledger
        // lock. Never acquire custody in reverse order here. An atomic read suffices: installing a prepared
        // receipt requires this ledger lock, held from the pre-row read through the custody replacement.
        let mut fitted = false;
        if let Some(prev) = current {
            let doc = crate::custody::Store::open(self.root(), &self.settings).doc()?;
            if let Some(rid) = crate::actuator::prepared_on(&doc, &id)? {
                let rec = &doc["receipts"][rid];
                if s(&row, "force_receipt") != rid || rec["payload"]["native"]["before"].as_object() != Some(prev)
                    || rec["after"]["native"].as_object() != Some(&row)
                {
                    return Err(format!("{id}: UNKNOWN: a prepared force needs recovery before another write"));
                }
                // The exact planned append already includes both the receipt id and any archive references.
                fitted = true;
            }
            crate::custody::check_fence(&doc, &id, s(&row, "by"))?;
        }
        if !fitted {
            crate::archive::Archive::of(&self.settings).fit(&mut row)?;
        }
        let line = self.ledger.line(&row).map_err(|f| self.fault(f))?;
        if self.fence.read()?.is_none() && self.ledger.offset() > 0 {
            // gen3 `_append_rows_unlocked`: an existing record no fence ever covered stays compatible and takes the row
            // unfenced (gen3 refuses only a criteria capture there, which gen5's record does not write).
            self.ledger.append_line(&line).map_err(|f| self.fault(f))?;
        } else {
            self.fenced(&line)?;
        }
        self.refresh()?;
        Ok(row)
    }

    /// gen3 `_append_rows_unlocked` (fleetd/follow.py:1135-1162): the pending intent naming the line, the append, then the
    /// committed cursor past it. A failure between the two leaves the intent pending, which every read then refuses until
    /// an operator reconciles it, as gen3's does.
    fn fenced(&mut self, line: &[u8]) -> Result<(), String> {
        let path = self.ledger.path().to_path_buf();
        let file = open_no_follow(&path, OpenOptions::new().read(true).write(true).create(true).mode(0o600), true)
            .map_err(|e| format!("follow-through ledger unwritable ({}): {e}", path.display()))?;
        let meta = file.metadata().map_err(|e| format!("native task ledger stat: {e}"))?;
        if !meta.is_file() || meta.nlink() != 1 || meta.uid() != euid() {
            return Err("native task ledger is not a private regular file".into());
        }
        if meta.len() != self.ledger.offset() { return Err("native task source changed before fence".into()); }
        file.sync_all().map_err(|e| format!("native task ledger sync: {e}"))?;
        let before = Point {
            path: self.fence.ledger().to_owned(), identity: fence::identity(&meta),
            offset: self.ledger.offset(), sha256: self.ledger.digest_hex(),
        };
        let mut after = fence::past(&before, self.ledger.digest(), line);
        let text = std::str::from_utf8(line).map_err(|e| format!("native task event is not UTF-8: {e}"))?;
        self.fence.save(&fence::pending(&before, &after, text))?;
        if self.ledger.append_line(line).is_err() { return Err("native task append incomplete; custody remains pending".into()); }
        match meta_id(&path) {
            Some(actual) if actual[..2] == before.identity[..2] && actual[2] as u64 == after.offset => after.identity = actual,
            _ => return Err("native task changed during append; custody remains pending".into()),
        }
        self.fence.save(&fence::committed(&after))?;
        Ok(())
    }
}

fn meta_key(path: &Path) -> Option<(u64, u64, u64)> { std::fs::symlink_metadata(path).ok().map(|m| (m.dev(), m.ino(), m.size())) }
fn meta_id(path: &Path) -> Option<[i64; 5]> { std::fs::symlink_metadata(path).map(|m| fence::identity(&m)).ok() }
fn reconcile_err(msg: &str, doc: &Doc) -> String { format!("{msg}; restore exact retained bytes, then reconcile --cursor {}", doc.token()) }

/// Project one ledger row into gen3's 7-field history entry (`at`, `ev`, `state`, `by`, `note`, `round`, `was`).
fn history_row(row: &Row) -> Row {
    let mut entry: Row = ["at", "ev", "state", "by", "note"].into_iter()
        .map(|k| (k.into(), row.get(k).cloned().unwrap_or(Value::Null)))
        .collect();
    entry.insert("round".into(), if s(row, "ev") == "round" { row.get("round").cloned().unwrap_or(Value::Null) } else { Value::Null });
    entry.insert("was".into(), Value::Null);
    entry
}

/// gen3 follow.py LEDGER_STATUS with task_row's ended words (follow.py:1319): the ledger status a native record state
/// reads as, or None for a state no row status names. The one table every reader of a record's status word goes through.
fn ledger_status(state: &str) -> Option<&'static str> {
    Some(match state {
        "open" | "orphaned" => "open",
        "active" | "late" | "met" => "in_progress",
        "done" => "closed",
        "abandoned" => "archived",
        _ => return None,
    })
}

/// The task-row status a record state reads as, open and in-progress as they are and every other state closed.
pub fn status(row: &Row) -> &'static str {
    match ledger_status(s(row, "state")) { Some(open @ ("open" | "in_progress")) => open, _ => "closed" }
}

/// gen3 capboard open_status's word: the row's ledger `status` where it carries one, else its native `state` in the
/// status word it means; None for a row with neither. A native record carries `state` and no `status`, so a reader of
/// raw records that reads `status` alone counts none of them (gen3 capboard.py open_status, 12-01).
pub fn status_word(row: &Row) -> Option<&str> {
    row.get("status").and_then(Value::as_str).or_else(|| ledger_status(s(row, "state")))
}

/// gen3 taskrows.owner_of: the row's real owner, or "" for none or a display placeholder (UNOWNED, -).
pub fn owner_of(row: &Row) -> &str {
    let owner = s(row, "owner").trim();
    if owner.eq_ignore_ascii_case("unowned") || owner == "-" { "" } else { owner }
}

/// gen3 taskrows.OPEN_STATUSES: the statuses a row is open under.
pub const OPEN_STATUSES: [&str; 2] = ["open", "in_progress"];

/// gen3 taskrows.P0_UNSTATED: the `p0_because` a top-priority row filed on the filer's word alone carries.
pub const P0_UNSTATED: &str = "UNSTATED: the filer's own claim (no --owner-asked, no --p0-because)";

/// gen3 taskrows.rank_key: (rank, sort key). A declared label outranks every priority (a negative slot); an unranked row
/// sorts after every rank; then numbered ids numerically, slugs by name, own-ledger ids by prefix and number.
pub type RankKey = (i64, (u8, String, u64, String));

pub fn rank_key(row: &Row, priorities: &[String], rank: &crate::settings::Rank) -> RankKey {
    let slot = row.get("labels").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str)
        .filter(|l| !rank.unranked_labels.iter().any(|u| u == l))
        .filter_map(|l| rank.labels.iter().position(|d| d == l)).min();
    let first = match slot {
        Some(slot) => -1 - slot as i64,
        None => {
            let mut got = row.get("priority").and_then(Value::as_str);
            let top = priorities.first().map(String::as_str).unwrap_or("P0");
            if s(row, "p0_because") == P0_UNSTATED && got == Some(top) {
                // gen3 _p0_unstated_rank: the dial when it is a rank, else the shipped P1 when that is, else the lowest.
                got = [rank.p0_unstated_rank.as_str(), "P1"].into_iter()
                    .find(|r| priorities.iter().any(|p| p == r))
                    .or(priorities.last().map(String::as_str));
            }
            got.and_then(|g| priorities.iter().position(|p| p == g)).unwrap_or(priorities.len()) as i64
        }
    };
    (first, sort_key(s(row, "id")))
}

/// gen3 taskrows.sort_key: `task/N` (any spelling taskrows' _NUM_ID reads) by number, then slugs, then own-ledger ids.
fn sort_key(id: &str) -> (u8, String, u64, String) {
    if let Some(n) = num_id(id) { return (0, String::new(), n, String::new()); }
    match own_id(id) {
        Some((prefix, n)) => (2, prefix.to_owned(), n, String::new()),
        None => (1, String::new(), 0, id.to_owned()),
    }
}

/// gen3 taskrows._NUM_ID: `N`, `#N`, `task/N` or `task-N` (1-6 digits, any case, spaces around).
pub fn num_id(token: &str) -> Option<u64> {
    let lower = token.trim().to_ascii_lowercase();
    let rest = lower.strip_prefix("task/").or_else(|| lower.strip_prefix("task-")).unwrap_or(&lower);
    let digits = rest.strip_prefix('#').unwrap_or(rest);
    (!digits.is_empty() && digits.len() <= 6 && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok()).flatten()
}

/// gen3 taskroutes.sort_key over PROJECT_ID: an unqualified `prefix/N` or `prefix#N` whose prefix is not `task`.
fn own_id(id: &str) -> Option<(&str, u64)> {
    let t = id.trim();
    let at = t.rfind(['/', '#'])?;
    let (prefix, n) = (&t[..at], &t[at + 1..]);
    let prefix_ok = prefix.len() <= 64
        && prefix.starts_with(|c: char| c.is_ascii_alphanumeric())
        && prefix.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    let n_ok = !n.is_empty() && n.len() <= 9 && !n.starts_with('0') && n.bytes().all(|b| b.is_ascii_digit());
    (prefix_ok && n_ok && !prefix.eq_ignore_ascii_case("task")).then(|| (prefix, n.parse().unwrap_or(0)))
}

/// gen3 taskrows.normalize_id with the fold's own-ledger routes: every spelling of a task id as `task/<n>` or
/// `task/<slug>`, or None (unparseable, never absent). Gen5's record publishes no own-ledger route, so a `prefix/N` id
/// normalizes to nothing, as gen3's does over a fold with no routes.
pub fn normalize_id(token: &str) -> Option<String> {
    if let Some(n) = num_id(token) { return Some(format!("task/{n}")); }
    let lower = token.trim().to_ascii_lowercase();
    let slug = lower.strip_prefix("task/").or_else(|| lower.strip_prefix("task-"))?;
    let ok = (2..=64).contains(&slug.len())
        && slug.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && slug.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !slug.bytes().all(|b| b.is_ascii_digit());
    ok.then(|| format!("task/{slug}"))
}

/// gen3 taskrows.claim_epoch over two accepted rows: a row in progress under an owner its prior did not hold it under,
/// at a new instant, is a claim; its `at`.
fn claim_epoch(row: &Row, prior: Option<&Row>) -> Option<f64> {
    if status(row) != "in_progress" || owner_of(row).is_empty() { return None; }
    if let Some(p) = prior {
        if (status(p) == "in_progress" && owner_of(p) == owner_of(row)) || p.get("at") == row.get("at") { return None; }
    }
    f(row, "at")
}

/// A ledger fault in the task record's own words (gen3 fleetd/follow.py and fleetd/ledgerfile.py).
/// sha256 hex of the first `n` bytes of `path`. A short file hashes what it holds, which will not
/// match a fence that names `n`.
fn prefix_sha(path: &Path, n: u64) -> Result<String, String> {
    let mut file = open_no_follow(path, OpenOptions::new().read(true), true).map_err(|e| format!("native task source: {e}"))?;
    let (mut hasher, mut left, mut buf) = (Sha256Running::new(), n, [0u8; 8192]);
    while left > 0 {
        let want = usize::try_from(left.min(buf.len() as u64)).unwrap_or(buf.len());
        let got = file.read(&mut buf[..want]).map_err(|e| format!("native task source: {e}"))?;
        if got == 0 { break; }
        hasher.update(&buf[..got]);
        left -= got as u64;
    }
    if n >= fleetd_infra::fs::COLD_FADVISE_BYTES {
        fleetd_infra::fs::fadvise_dontneed_range(&file, 0, n);
    }
    Ok(hasher.hexdigest())
}

fn said(path: &Path, fault: Fault) -> String {
    match fault {
        Fault::Busy => format!("follow-through ledger unwritable ({})", path.display()),
        Fault::NotPrivate => "native task ledger is not a private regular file".into(),
        Fault::Read(why) => why,
        Fault::TooBig(cap) => format!("native task event exceeds the ledger cap ({cap} bytes; tasks.archive_trigger_pct)"),
        Fault::Open(e) => format!("follow-through ledger unwritable ({}): {e}", path.display()),
        Fault::Torn => "the task record ends in a torn row; recovery must complete it before an append".into(),
        Fault::Write(e) => format!("native task record refused the event: {e}"),
    }
}

fleetd_infra::heap_opaque!(HistorySlot);
fleetd_infra::heap_size!(Fold; records, history, placed, claimed_at, reports, history_evicted, history_fronts);

impl Record {
    /// The task record's fold split into two readings so the latest-row table and the bounded history
    /// index are measured apart:
    /// - `records_owner`: `records`, `placed`, `claimed_at`, `reports` under `union::CENSUS_BOUND`.
    /// - `history_owner`: `history`, `history_fronts`, `history_evicted` under
    ///   `tasks.record_history_max_rows`/`tasks.record_history_max_bytes`.
    pub fn census(
        &self,
        records_owner: &str,
        records_source: &str,
        history_owner: &str,
        history_source: &str,
    ) -> [fleetd_infra::heap::Reading; 2] {
        use fleetd_infra::heap::{take_sampled, HeapSize, Reading};
        take_sampled();
        let records_bytes = self
            .fold
            .records
            .heap_bytes()
            .saturating_add(self.fold.placed.heap_bytes())
            .saturating_add(self.fold.claimed_at.heap_bytes())
            .saturating_add(self.fold.reports.heap_bytes()) as u64;
        let records = Reading::new(records_owner, records_source, crate::union::CENSUS_BOUND)
            .entries(self.fold.records.len())
            .bytes(records_bytes);

        let history_bytes = self
            .fold
            .history
            .heap_bytes()
            .saturating_add(self.fold.history_fronts.heap_bytes())
            .saturating_add(self.fold.history_evicted.heap_bytes()) as u64;
        let history = Reading::new(history_owner, history_source, HISTORY_CENSUS_BOUND)
            .bound(self.settings.record_history_max_rows)
            .bound_bytes(self.settings.record_history_max_bytes as u64)
            .entries(self.fold.history_slots)
            .bytes(history_bytes);

        [records, history]
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_history_does_not_keep_note_bodies_resident_in_ram() {
        let dir = std::env::temp_dir().join(format!(
            "gen5-record-history-heap-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("follow.jsonl");
        let note = "x".repeat(2048);
        let mut lines = String::new();
        for i in 0..500usize {
            let ev = if i == 0 { "add" } else { "comment" };
            let row = serde_json::json!({
                "id": "task/1",
                "kind": "task",
                "state": "open",
                "at": 1_700_000_000.0 + i as f64,
                "created": 1_700_000_000.0,
                "ev": ev,
                "by": "tester",
                "note": note,
            });
            lines.push_str(&serde_json::to_string(&row).unwrap());
            lines.push('\n');
        }
        std::fs::write(&path, lines).unwrap();

        let settings = Settings::load(&dir).unwrap();
        let rec = Record::open(&dir, settings).unwrap();
        let hist_bytes = rec.history_heap_bytes();
        let hist = rec.history("task/1").unwrap();
        assert_eq!(hist.len(), 500);
        assert_eq!(s(&hist[0], "ev"), "add");
        assert_eq!(s(&hist[499], "note").len(), 2048);
        assert_eq!(hist[0].get("was"), Some(&Value::Null));
        let window = rec.history_between("task/1", 1_700_000_010.0, 1_700_000_015.0).unwrap();
        assert_eq!(window.len(), 6);
        assert!(rec.history_between("task/1", 1_800_000_000.0, 1_800_000_100.0).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            hist_bytes < 64_000,
            "Record::fold.history must not hold 1 MiB of history note payloads in RAM; got {hist_bytes} bytes"
        );
    }

    /// A history slot is an offset into the ledger the fold read. When the file under it changes (rewritten in place, or
    /// cut short) the slot no longer holds this record's row: the history must say so, never answer another record's
    /// rows as this one's or drop the rows that did not read.
    #[test]
    fn a_history_slot_that_reads_another_row_or_nothing_is_an_error_never_a_short_history() {
        let dir = std::env::temp_dir().join(format!("gen5-record-history-slots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("follow.jsonl");
        let ledger = |id: &str, note: &str| {
            let mut lines = String::new();
            for i in 0..4usize {
                let row = serde_json::json!({
                    "id": id, "kind": "task", "state": "open", "at": 1_700_000_000.0 + i as f64,
                    "created": 1_700_000_000.0, "ev": if i == 0 { "add" } else { "comment" }, "by": "tester", "note": note,
                });
                lines.push_str(&serde_json::to_string(&row).unwrap());
                lines.push('\n');
            }
            lines
        };
        std::fs::write(&path, ledger("task/1", "mine")).unwrap();
        let rec = Record::open(&dir, Settings::load(&dir).unwrap()).unwrap();
        assert_eq!(rec.history("task/1").unwrap().len(), 4);

        // The same bytes but another id at every offset: no row of it is task/1's.
        std::fs::write(&path, ledger("task/2", "else")).unwrap();
        let err = rec.history("task/1").expect_err("another record's rows read as task/1's history");
        assert!(err.contains("history short") && err.contains("holds no line of task/1"), "{err}");
        let err = rec.history_between("task/1", 1_700_000_001.0, 1_700_000_002.0).expect_err("windowed read too");
        assert!(err.contains("history short (2 rows indexed)"), "{err}");

        // Cut short: the last two rows do not read at all.
        let whole = ledger("task/1", "mine");
        let cut: usize = whole.split_inclusive('\n').take(2).map(str::len).sum();
        std::fs::write(&path, &whole[..cut]).unwrap();
        let err = rec.history("task/1").expect_err("a short history answered as whole");
        assert!(err.contains("history short (4 rows indexed)"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The history index is bounded by `tasks.record_history_max_rows`/`_max_bytes` (12-14 heap census:
    /// ~33 MB, ~26k slots, reported UNBOUNDED). Past a cap the fold evicts oldest-offset slots first; an
    /// id that lost any refuses its history BY NAME — never a short one — while the record itself
    /// (latest row per id, `records`) still answers whole. Under the caps nothing evicts.
    #[test]
    fn the_history_index_evicts_past_its_bounds_and_refuses_by_name_never_short() {
        let ledger_rows = |ids: &[(&str, usize)]| {
            let mut lines = String::new();
            for (id, n) in ids {
                for i in 0..*n {
                    let row = serde_json::json!({
                        "id": id, "kind": "task", "state": "open",
                        "at": 1_700_000_000.0 + i as f64,
                        "created": 1_700_000_000.0, "ev": if i == 0 { "add" } else { "comment" },
                        "by": "tester", "note": "n",
                    });
                    lines.push_str(&serde_json::to_string(&row).unwrap());
                    lines.push('\n');
                }
            }
            lines
        };
        let open = |tag: &str, settings: &str| {
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
            let dir = std::env::temp_dir().join(format!("gen5-record-history-bound-{tag}-{}-{nanos}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("follow.jsonl"), ledger_rows(&[("task/1", 8), ("task/2", 8)])).unwrap();
            std::fs::write(dir.join("settings.json"), settings).unwrap();
            let rec = Record::open(&dir, Settings::load(&dir).unwrap()).unwrap();
            (dir, rec)
        };

        // Over the row cap: 16 slots folded against a cap of 10 evicts task/1 wholesale (all 8 of its
        // now-unreadable slots dropped immediately), leaving task/2's 8 complete readable slots.
        let (dir, rec) = open("rows", r#"{"tasks.record_history_max_rows": 10, "tasks.record_history_max_bytes": 1048576}"#);
        assert_eq!(rec.fold.history_slots, 8, "evicting task/1 must drop all its dead slots, leaving only task/2's 8");
        assert!(rec.fold.history_evicted.contains("task/1"), "task/1 lost its oldest slots without being marked evicted");
        assert!(!rec.fold.history.contains_key("task/1"), "evicted task/1 must not retain dead slots in history");
        assert!(!rec.fold.history_evicted.contains("task/2"), "task/2's slots are all newer than the cap reach");
        let err = rec.history("task/1").expect_err("an evicted history answered short");
        assert!(err.contains("tasks.record_history_max_rows") && err.contains("the ledger retains every row"), "{err}");
        let err = rec.history_between("task/1", 0.0, f64::MAX).expect_err("the windowed read must refuse too");
        assert!(err.contains("tasks.record_history_max_rows"), "{err}");
        // task/2 retained whole answers as today; the records map never evicts.
        assert_eq!(rec.history("task/2").unwrap().len(), 8);
        assert_eq!(s(rec.get("task/1").unwrap(), "state"), "open");
        assert_eq!(rec.items(true).len(), 2);
        assert_eq!(rec.unread(), 0);
        let _ = std::fs::remove_dir_all(&dir);

        // Over the byte cap alone (rows cap high): 100 bytes is under one id's fixed index cost, so
        // every slot evicts as it lands and both histories refuse — the record still answers.
        let (dir, rec) = open("bytes", r#"{"tasks.record_history_max_rows": 100000, "tasks.record_history_max_bytes": 100}"#);
        assert_eq!(rec.fold.history_slots, 0);
        assert!(rec.fold.history_evicted.contains("task/1") && rec.fold.history_evicted.contains("task/2"));
        assert!(rec.history("task/2").expect_err("byte-cap eviction answered a history").contains("tasks.record_history_max_bytes"));
        assert!(rec.get("task/1").is_some() && rec.items(true).len() == 2);
        let _ = std::fs::remove_dir_all(&dir);

        // Under both caps nothing evicts and history answers whole (the defaults' shape at small scale).
        let (dir, rec) = open("under", "{}");
        assert_eq!(rec.fold.history_slots, 16);
        assert!(rec.fold.history_evicted.is_empty());
        assert_eq!(rec.history("task/1").unwrap().len(), 8);
        assert_eq!(rec.history_between("task/2", 1_700_000_003.0, 1_700_000_005.0).unwrap().len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Subsequent rows on an already-evicted id must neither re-enter `history`/`history_fronts` nor evict
    /// another healthy id's complete readable history; evicting an id drops all of its dead slots immediately.
    #[test]
    fn evicted_id_does_not_reenter_history_or_starve_healthy_ids() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("gen5-record-evicted-starve-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut lines = String::new();
        let mut seq = 0usize;
        let mut push = |id: &str, note: &str| {
            let row = serde_json::json!({
                "id": id, "kind": "task", "state": "open",
                "at": 1_700_000_000.0 + seq as f64,
                "created": 1_700_000_000.0,
                "ev": if seq == 0 { "add" } else { "comment" },
                "by": "tester", "note": note,
            });
            seq += 1;
            lines.push_str(&serde_json::to_string(&row).unwrap());
            lines.push('\n');
        };
        // task/1 lands 3 rows, task/2 lands 5 rows (crossing cap 6 -> task/1 evicted), then task/1 lands 10 more rows.
        for i in 0..3 { push("task/1", &format!("early-{i}")); }
        for i in 0..5 { push("task/2", &format!("healthy-{i}")); }
        for i in 0..10 { push("task/1", &format!("later-{i}")); }

        std::fs::write(dir.join("follow.jsonl"), lines).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            r#"{"tasks.record_history_max_rows": 6, "tasks.record_history_max_bytes": 1048576}"#,
        ).unwrap();
        let rec = Record::open(&dir, Settings::load(&dir).unwrap()).unwrap();

        assert!(rec.fold.history_evicted.contains("task/1"), "task/1 should be evicted");
        assert!(!rec.fold.history.contains_key("task/1"), "evicted task/1 must not retain or re-accumulate dead slots");
        assert_eq!(rec.fold.history_fronts.len(), 1, "only healthy task/2 should remain in history_fronts");
        assert_eq!(rec.fold.history_slots, 5, "only task/2's 5 readable slots should occupy the budget");
        assert!(!rec.fold.history_evicted.contains("task/2"), "evicted task/1 starved healthy task/2");
        assert_eq!(rec.history("task/2").unwrap().len(), 5, "healthy task/2 must keep its complete readable history");
        assert!(rec.history("task/1").is_err(), "evicted task/1 must still refuse by name");
        assert_eq!(s(rec.get("task/1").unwrap(), "note"), "later-9", "latest row for evicted task/1 still updates");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Lowering `tasks.record_history_max_rows` or `tasks.record_history_max_bytes` via `Record::reread()`
    /// must trim the history index immediately without waiting for another ledger row.
    #[test]
    fn reread_with_lowered_history_bounds_immediately_trims_index() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("gen5-record-reread-trim-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut lines = String::new();
        for (id, base) in [("task/1", 0usize), ("task/2", 100usize)] {
            for i in 0..8usize {
                let row = serde_json::json!({
                    "id": id, "kind": "task", "state": "open",
                    "at": 1_700_000_000.0 + (base + i) as f64,
                    "created": 1_700_000_000.0,
                    "ev": if i == 0 { "add" } else { "comment" },
                    "by": "tester", "note": "n",
                });
                lines.push_str(&serde_json::to_string(&row).unwrap());
                lines.push('\n');
            }
        }
        std::fs::write(dir.join("follow.jsonl"), lines).unwrap();
        std::fs::write(dir.join("settings.json"), "{}").unwrap();

        let mut rec = Record::open(&dir, Settings::load(&dir).unwrap()).unwrap();
        assert_eq!(rec.fold.history_slots, 16);
        assert!(rec.fold.history_evicted.is_empty());

        // Lower max_rows without appending any ledger row: task/1 must be trimmed immediately.
        std::fs::write(
            dir.join("settings.json"),
            r#"{"tasks.record_history_max_rows": 10, "tasks.record_history_max_bytes": 1048576}"#,
        ).unwrap();
        rec.reread(Settings::load(&dir).unwrap());
        assert_eq!(rec.fold.history_slots, 8, "reread must trim history_slots under lowered max_rows immediately");
        assert!(rec.fold.history_evicted.contains("task/1"));
        assert!(!rec.fold.history.contains_key("task/1"));
        assert!(rec.history("task/1").is_err());
        assert_eq!(rec.history("task/2").unwrap().len(), 8);

        // Lower max_bytes without appending any ledger row: task/2 must also be trimmed immediately.
        std::fs::write(
            dir.join("settings.json"),
            r#"{"tasks.record_history_max_rows": 100000, "tasks.record_history_max_bytes": 100}"#,
        ).unwrap();
        rec.reread(Settings::load(&dir).unwrap());
        assert_eq!(rec.fold.history_slots, 0, "reread must trim history_slots under lowered max_bytes immediately");
        assert!(rec.fold.history.is_empty());
        assert!(rec.fold.history_fronts.is_empty());
        assert!(rec.fold.history_evicted.contains("task/2"));
        assert!(rec.fold.history_bytes > 0, "history_bytes must account for history_evicted entries");
        assert!(rec.history("task/2").is_err());
        assert!(rec.get("task/1").is_some() && rec.get("task/2").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Heap census separates `tasks.record` (latest row per id, unbounded by history settings) from
    /// `tasks.record.history` (the bounded history index), so large latest-row notes do not inflate the
    /// history reading's bytes or entries.
    #[test]
    fn census_splits_record_latest_rows_from_bounded_history_index() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("gen5-record-census-split-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let big_note = "z".repeat(24_000);
        let mut lines = String::new();
        for i in 0..4usize {
            let row = serde_json::json!({
                "id": "task/1", "kind": "task", "state": "open",
                "at": 1_700_000_000.0 + i as f64,
                "created": 1_700_000_000.0,
                "ev": if i == 0 { "add" } else { "comment" },
                "by": "tester",
                "note": if i == 3 { big_note.as_str() } else { "small" },
            });
            lines.push_str(&serde_json::to_string(&row).unwrap());
            lines.push('\n');
        }
        std::fs::write(dir.join("follow.jsonl"), lines).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            r#"{"tasks.record_history_max_rows": 512, "tasks.record_history_max_bytes": 262144}"#,
        ).unwrap();

        let tasks = crate::Tasks::open(&dir);
        tasks.with_record(|_| Ok(())).unwrap();
        let readings = fleetd_infra::duty::Duty::census(&tasks);
        let rec = readings.iter().find(|r| r.owner == "tasks.record").expect("tasks.record reading");
        let hist = readings.iter().find(|r| r.owner == "tasks.record.history").expect("tasks.record.history reading");

        assert_eq!(rec.bound_kind, crate::union::CENSUS_BOUND, "{rec:?}");
        assert_eq!((rec.bound, rec.bound_bytes), (None, None), "{rec:?}");
        assert_eq!(rec.entries, 1, "{rec:?}");
        assert!(rec.bytes.unwrap_or(0) >= 24_000, "tasks.record must measure the 24 KiB latest row: {rec:?}");

        assert_eq!(hist.bound_kind, HISTORY_CENSUS_BOUND, "{hist:?}");
        assert_eq!(hist.bound, Some(512), "{hist:?}");
        assert_eq!(hist.bound_bytes, Some(262_144), "{hist:?}");
        assert_eq!(hist.entries, 4, "{hist:?}");
        assert!(
            hist.bytes.unwrap_or(u64::MAX) < 5_000,
            "tasks.record.history must measure only the compact history index, apart from records: {hist:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
