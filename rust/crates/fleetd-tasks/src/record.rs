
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
    claimed_at: HashMap<String, f64>,
    reports: HashMap<String, (String, String)>,
    /// Active sweep ordered-rest hand-offs (`id -> (from_seat, to_lead)`), updated incrementally on every
    /// custody revision (`handoff::is_custody_ev`) so `handoff::return_rested_rows` never re-reads
    /// `follow.jsonl` history slots from disk.
    rest_handoffs: HashMap<String, (String, String)>,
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
    fence: Fence,
    /// Identity (dev, ino, size, mtime_ns, ctime_ns) the last successful proved() accepted.
    proved_id: Option<[i64; 5]>,
    fold: Fold,
    /// Moves on every read that folded a row or started over: what a view derived from the record is kept against.
    generation: u64,
    /// Last checkpointed ledger offset (0 on a cold open without checkpoint); compared against
    /// `follow.fold_checkpoint_tail_bytes` on each tail fold.
    checkpoint_offset: u64,
    /// True once the folded tail past `checkpoint_offset` reaches `follow.fold_checkpoint_tail_bytes`.
    #[allow(dead_code)]
    checkpoint_due: bool,
}

impl Record {
    pub fn open(root: &Path, settings: Settings) -> Result<Record, String> {
        let path = root.join(&settings.ledger_file);
        let ledger = Ledger::open(path.clone(), settings.ledger).map_err(|f| said(&path, f))?;
        let mut record = Record {
            root: root.to_path_buf(), fence: Fence::of(&path)?, proved_id: None, ledger, settings,
            fold: Fold::default(), generation: 0, checkpoint_offset: 0, checkpoint_due: false,
        };
        record.refresh()?;
        Ok(record)
    }

    pub fn path(&self) -> &Path { self.ledger.path() }

    pub fn reread(&mut self, mut settings: Settings) {
        settings.ledger_file = std::mem::take(&mut self.settings.ledger_file);
        self.ledger.set_bounds(settings.ledger);
        self.settings = settings;
        self.bound_history();
        self.checkpoint_due = self.should_checkpoint(self.checkpoint_offset);
    }

    /// The record's generation: equal across two reads only when nothing was folded between them.
    pub fn generation(&self) -> u64 { self.generation }

    pub(crate) fn should_checkpoint(&self, checkpoint_offset: u64) -> bool {
        let current = self.ledger.offset();
        if current <= checkpoint_offset {
            return false;
        }
        let tail = self.settings.follow_fold_checkpoint_tail_bytes;
        tail == 0 || current - checkpoint_offset >= tail
    }

    /// The state root the record lives beneath.
    pub fn root(&self) -> &Path { &self.root }

    fn fault(&self, f: Fault) -> String { said(self.ledger.path(), f) }

    /// Fold what was appended since the last read.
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

    fn proved(&mut self, doc: &Doc, key: (u64, u64, u64)) -> Result<(), String> {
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
        self.checkpoint_due = self.should_checkpoint(self.checkpoint_offset);
        Ok(())
    }

    fn fold_row(&mut self, row: Row, offset: u64, size: usize) {
        let Some(id) = row.get("id").and_then(Value::as_str).map(str::to_owned) else { self.fold.unread += 1; return };
        if !["task", "goal"].contains(&s(&row, "kind")) || !STATES.contains(&s(&row, "state")) { self.fold.unread += 1; return }
        if matches!(s(&row, "ev"), "report-add" | "report-count") {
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
        if crate::handoff::is_custody_ev(s(&row, "ev")) {
            if let Some((seat, lead)) = crate::handoff::sweep_rest_handoff(&row) {
                self.fold.rest_handoffs.insert(id.clone(), (seat.to_owned(), lead.to_owned()));
            } else {
                self.fold.rest_handoffs.remove(&id);
            }
        }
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

    pub fn unread(&self) -> u64 { self.fold.unread }

    pub fn ever_placed(&self) -> impl Iterator<Item = &String> { self.fold.placed.iter() }

    pub fn claimed_at(&self, id: &str) -> Option<f64> { self.fold.claimed_at.get(id).copied() }

    /// The report a replay key names: (the id it named, the request it carried).
    pub fn report(&self, key: &str) -> Option<(&str, &str)> {
        self.fold.reports.get(key).map(|(id, request)| (id.as_str(), request.as_str()))
    }

    /// Ids whose latest custody revision (`add`/`handoff`/`claim`/`place`/`move`) is a sweep ordered-rest hand-off:
    /// `(id, (from_seat, to_lead))`.
    pub(crate) fn rest_handoffs(&self) -> impl Iterator<Item = (&String, &(String, String))> {
        self.fold.rest_handoffs.iter()
    }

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

    pub fn items(&self, include_closed: bool) -> Vec<&Row> { self.items_where(|r| include_closed || !closed(r)) }

    /// The records `keep` passes, in `items`' order: the filter runs before the sort, so a reader that wants a few rows
    /// of a mostly closed record never sorts or copies the rest.
    pub fn items_where(&self, mut keep: impl FnMut(&Row) -> bool) -> Vec<&Row> {
        let mut out: Vec<&Row> = self.fold.records.values().filter(|r| keep(r)).collect();
        out.sort_by(|a, b| f(a, "created").unwrap_or(0.0).total_cmp(&f(b, "created").unwrap_or(0.0)).then_with(|| s(a, "id").cmp(s(b, "id"))));
        out
    }

    /// Run `write` under the record's writer lock, with the fold caught up first.
    pub fn locked<T>(&mut self, write: impl FnOnce(&mut Record) -> Result<T, String>) -> Result<T, String> {
        self.locked_to(&mut std::io::stderr(), write)
    }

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
            let doc = crate::custody::Store::open(self.root(), &self.settings).doc_summary()?;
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
            self.ledger.append_line(&line).map_err(|f| self.fault(f))?;
        } else {
            self.fenced(&line)?;
        }
        self.refresh()?;
        Ok(row)
    }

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

fn history_row(row: &Row) -> Row {
    let mut entry: Row = ["at", "ev", "state", "by", "note"].into_iter()
        .map(|k| (k.into(), row.get(k).cloned().unwrap_or(Value::Null)))
        .collect();
    entry.insert("round".into(), if s(row, "ev") == "round" { row.get("round").cloned().unwrap_or(Value::Null) } else { Value::Null });
    entry.insert("was".into(), Value::Null);
    entry
}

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

pub fn status_word(row: &Row) -> Option<&str> {
    row.get("status").and_then(Value::as_str).or_else(|| ledger_status(s(row, "state")))
}

/// The status word a row is judged STARTABLE by (may a seat begin it now?), which is not the word it is counted
/// open by. A native record's state is a follow-through clock: `active` is a clock revised after it ran late
/// (goals.rs revise, `slowed`), `late` a due that passed; neither says a seat is working the row, so a native open,
/// orphaned, active or late record reads `open` here, though `union::task_row` folds active and late to
/// `in_progress` for the readers that count load. A seat working a native row shows by its claim, lane or dispatch
/// refs (`actuator::row_reason`), never its clock. A ledger row, with no record state, keeps its own status: there
/// `in_progress` was a seat's own word that it started.
pub fn work_status(row: &Row) -> Option<&str> {
    match s(row, "state") {
        "open" | "orphaned" | "active" | "late" => Some("open"),
        native if STATES.contains(&native) => ledger_status(native),
        _ => row.get("status").and_then(Value::as_str),
    }
}

pub fn owner_of(row: &Row) -> &str {
    let owner = s(row, "owner").trim();
    if owner.eq_ignore_ascii_case("unowned") || owner == "-" { "" } else { owner }
}

pub const OPEN_STATUSES: [&str; 2] = ["open", "in_progress"];

pub const P0_UNSTATED: &str = "UNSTATED: the filer's own claim (no --owner-asked, no --p0-because)";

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
                got = [rank.p0_unstated_rank.as_str(), "P1"].into_iter()
                    .find(|r| priorities.iter().any(|p| p == r))
                    .or(priorities.last().map(String::as_str));
            }
            got.and_then(|g| priorities.iter().position(|p| p == g)).unwrap_or(priorities.len()) as i64
        }
    };
    (first, sort_key(s(row, "id")))
}

fn sort_key(id: &str) -> (u8, String, u64, String) {
    if let Some(n) = num_id(id) { return (0, String::new(), n, String::new()); }
    match own_id(id) {
        Some((prefix, n)) => (2, prefix.to_owned(), n, String::new()),
        None => (1, String::new(), 0, id.to_owned()),
    }
}

pub fn num_id(token: &str) -> Option<u64> {
    let lower = token.trim().to_ascii_lowercase();
    let rest = lower.strip_prefix("task/").or_else(|| lower.strip_prefix("task-")).unwrap_or(&lower);
    let digits = rest.strip_prefix('#').unwrap_or(rest);
    (!digits.is_empty() && digits.len() <= 6 && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok()).flatten()
}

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

fn claim_epoch(row: &Row, prior: Option<&Row>) -> Option<f64> {
    if status(row) != "in_progress" || owner_of(row).is_empty() { return None; }
    if let Some(p) = prior {
        if (status(p) == "in_progress" && owner_of(p) == owner_of(row)) || p.get("at") == row.get("at") { return None; }
    }
    f(row, "at")
}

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
fleetd_infra::heap_size!(Fold; records, history, placed, claimed_at, reports, rest_handoffs, history_evicted, history_fronts);

impl Record {
    /// The task record's fold split into two readings so the latest-row table and the bounded history
    /// index are measured apart:
    /// - `records_owner`: `records`, `placed`, `claimed_at`, `reports`, `rest_handoffs` under `union::CENSUS_BOUND`.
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
            .saturating_add(self.fold.reports.heap_bytes())
            .saturating_add(self.fold.rest_handoffs.heap_bytes()) as u64;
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
    fn work_status_reads_a_native_clock_as_open_and_a_ledger_word_as_said() {
        let row = |v: Value| v.as_object().cloned().unwrap();
        for state in ["open", "orphaned", "active", "late"] {
            let folded = crate::union::task_row(&row(serde_json::json!({"id": "task/1", "kind": "task", "state": state})));
            assert_eq!(work_status(&folded), Some("open"), "{state}");
        }
        assert_eq!(work_status(&row(serde_json::json!({"state": "met"}))), Some("in_progress"));
        assert_eq!(work_status(&row(serde_json::json!({"state": "done", "status": "closed"}))), Some("closed"));
        assert_eq!(work_status(&row(serde_json::json!({"status": "in_progress"}))), Some("in_progress"));
        assert_eq!(work_status(&row(serde_json::json!({"status": "open"}))), Some("open"));
        assert_eq!(work_status(&row(serde_json::json!({}))), None);
    }

    #[test]
    fn record_history_does_not_keep_note_bodies_resident_in_ram() {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-record-history-heap-{}",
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
        let dir = std::env::temp_dir().join(format!("fleetd-record-history-slots-{}", std::process::id()));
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

    /// The history index is bounded by `tasks.record_history_max_rows`/`_max_bytes`. Past a cap the fold evicts
    /// oldest-offset slots first; an id that lost any refuses its history BY NAME — never a short one — while the
    /// record itself (latest row per id, `records`) still answers whole. Under the caps nothing evicts.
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
            let dir = std::env::temp_dir().join(format!("fleetd-record-history-bound-{tag}-{}-{nanos}", std::process::id()));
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
        let dir = std::env::temp_dir().join(format!("fleetd-record-evicted-starve-{}-{nanos}", std::process::id()));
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
        let dir = std::env::temp_dir().join(format!("fleetd-record-reread-trim-{}-{nanos}", std::process::id()));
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
        let dir = std::env::temp_dir().join(format!("fleetd-record-census-split-{}-{nanos}", std::process::id()));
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

    #[test]
    fn follow_checkpoint_tail_bytes_and_read_lock_wait_ms_take_effect() {
        let dir = std::env::temp_dir().join(format!("fleetd-tasks-follow-cp-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let row = serde_json::json!({
            "id": "task/1", "kind": "task", "state": "open",
            "at": 1_700_000_000.0, "created": 1_700_000_000.0, "ev": "add", "by": "tester", "title": "hello"
        });
        std::fs::write(dir.join("follow.jsonl"), format!("{row}\n")).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            r#"{"follow.fold_checkpoint_tail_bytes": 500, "follow.read_lock_wait_ms": 0}"#,
        )
        .unwrap();

        let tasks = crate::Tasks::open(&dir);
        // 1. follow.fold_checkpoint_tail_bytes bounds when a checkpoint is due.
        tasks
            .with_record(|rec| {
                assert!(!rec.checkpoint_due, "small ledger under 500B tail should not mark checkpoint_due");
                assert!(!rec.should_checkpoint(0), "small ledger under 500B tail should not checkpoint");
                let cur = rec.ledger.offset();
                assert!(!rec.should_checkpoint(cur), "unmoved fold never checkpoints");
                Ok(())
            })
            .unwrap();
        std::fs::write(
            dir.join("settings.json"),
            r#"{"follow.fold_checkpoint_tail_bytes": 0, "follow.read_lock_wait_ms": 0}"#,
        )
        .unwrap();
        tasks
            .with_record(|rec| {
                assert!(rec.checkpoint_due, "tail_bytes=0 marks checkpoint_due on reread");
                assert!(rec.should_checkpoint(0), "tail_bytes=0 checkpoints on any move");
                let cur = rec.ledger.offset();
                assert!(!rec.should_checkpoint(cur), "unmoved fold still never checkpoints");
                Ok(())
            })
            .unwrap();

        // 2. follow.read_lock_wait_ms=0 fails immediately as UNKNOWN while the fold lock is held.
        let held = tasks.folds.record.lock().unwrap();
        let err = tasks.with_record(|_| Ok(())).expect_err("contended lock must return UNKNOWN");
        drop(held);
        assert!(err.contains("UNKNOWN") && err.contains("follow.read_lock_wait_ms"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `Record::publish()` reads `custody.json` through `Store::doc_summary()` rather than full
    /// `Store::doc()`, reading 0 bytes on a warm summary cache while preserving exact prepared-force
    /// receipt and override fence enforcement.
    #[test]
    fn publish_uses_doc_summary_with_zero_rereads_and_enforces_receipt_and_fence() {
        use fleetd_infra::fs::{replace_atomic, ReplaceOptions};
        const BODY_PAD_BYTES: usize = 512 * 1024;

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "record-publish-summary-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let prev1 = serde_json::json!({
            "id": "task/1", "kind": "task", "state": "open", "rev": 1, "by": "alice", "title": "plain"
        });
        let prev2 = serde_json::json!({
            "id": "task/2", "kind": "task", "state": "open", "rev": 1, "by": "bob", "title": "fenced"
        });
        let prev3 = serde_json::json!({
            "id": "task/3", "kind": "task", "state": "open", "rev": 1, "by": "alice", "title": "forced"
        });
        let planned3 = serde_json::json!({
            "id": "task/3", "kind": "task", "state": "active", "rev": 2, "by": "carol",
            "title": "forced", "force_receipt": "rcpt-1"
        });
        let mut ledger_text = String::new();
        for row in [&prev1, &prev2, &prev3] {
            ledger_text.push_str(&serde_json::to_string(row).unwrap());
            ledger_text.push('\n');
        }
        std::fs::write(dir.join("follow.jsonl"), ledger_text).unwrap();

        let st = Settings::from_values(&serde_json::Map::new()).unwrap();
        let store_path = dir.join(&st.custody_store_file);
        let pad = "p".repeat(BODY_PAD_BYTES);
        let custody_doc = serde_json::json!({
            "nouns": {"row": {"task/1": 1, "task/2": 1, "task/3": 1}},
            "leases": {},
            "receipts": {
                "rcpt-1": {
                    "state": "prepared",
                    "payload": {
                        "action": "force",
                        "row_id": "task/3",
                        "native": {"before": prev3}
                    },
                    "after": {"native": planned3}
                }
            },
            "overrides": {
                "items": {
                    "1": {
                        "id": 1,
                        "row_id": "task/2",
                        "active": true,
                        "old_holder": "bob",
                        "new_holder": "alice",
                        "by": "admin",
                        "reason": "reassign",
                        "undo": "undo-1"
                    }
                }
            },
            "bodies": {"row": {"task/1": {"pad": pad}}}
        });
        // Write externally (unsettled inside the racy window so DOC_CACHE stays cold), then warm
        // SUMMARY_CACHE once: if publish() called Store::doc(), store_reads() would increment!
        let custody_bytes = serde_json::to_vec(&custody_doc).unwrap();
        replace_atomic(&store_path, &custody_bytes, ReplaceOptions { mode: 0o600 }).unwrap();
        let store = crate::custody::Store::open(&dir, &st);
        assert!(store.doc_summary().is_ok());

        let mut record = Record::open(&dir, st).unwrap();

        // 1) Normal publish hits SUMMARY_CACHE with 0 custody store reads and < 64 KiB rchar.
        let before_reads = crate::custody::store_reads();
        let before_rchar = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        let next1 = serde_json::json!({
            "id": "task/1", "kind": "task", "state": "open", "rev": 2, "by": "alice", "title": "updated"
        });
        record
            .locked(|r| {
                let cur = r.get("task/1").unwrap().clone();
                r.publish(next1.as_object().unwrap().clone(), Expect::Row(&cur))
            })
            .unwrap();
        let reads = crate::custody::store_reads() - before_reads;
        let rchar_delta = fleetd_infra::proc::thread_read_bytes()
            .unwrap_or(0)
            .saturating_sub(before_rchar);
        assert_eq!(reads, 0, "Record::publish must use doc_summary() with 0 full-doc reads");
        assert!(
            rchar_delta < 64 * 1024,
            "Record::publish read {rchar_delta} B on a {BODY_PAD_BYTES} B custody store"
        );

        // 2) Override fence still blocks fenced seat `bob` while allowing `alice`.
        let blocked2 = serde_json::json!({
            "id": "task/2", "kind": "task", "state": "open", "rev": 2, "by": "bob", "title": "blocked"
        });
        let err = record
            .locked(|r| {
                let cur = r.get("task/2").unwrap().clone();
                r.publish(blocked2.as_object().unwrap().clone(), Expect::Row(&cur))
            })
            .unwrap_err();
        assert!(err.contains("fenced off task/2"), "unexpected fence error: {err}");

        let allowed2 = serde_json::json!({
            "id": "task/2", "kind": "task", "state": "open", "rev": 2, "by": "alice", "title": "allowed"
        });
        record
            .locked(|r| {
                let cur = r.get("task/2").unwrap().clone();
                r.publish(allowed2.as_object().unwrap().clone(), Expect::Row(&cur))
            })
            .unwrap();

        // 3) Prepared force receipt blocks mismatched writes and admits exact planned witness row.
        let mismatch3 = serde_json::json!({
            "id": "task/3", "kind": "task", "state": "open", "rev": 2, "by": "alice", "title": "other"
        });
        let err = record
            .locked(|r| {
                let cur = r.get("task/3").unwrap().clone();
                r.publish(mismatch3.as_object().unwrap().clone(), Expect::Row(&cur))
            })
            .unwrap_err();
        assert!(err.contains("prepared force"), "unexpected receipt error: {err}");

        record
            .locked(|r| {
                let cur = r.get("task/3").unwrap().clone();
                r.publish(planned3.as_object().unwrap().clone(), Expect::Row(&cur))
            })
            .unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `Fold::rest_handoffs` survives history-index eviction and resets cleanly when the ledger is truncated/replaced.
    #[test]
    fn rest_handoffs_survives_history_eviction_and_resets_on_compaction() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "fleetd-record-rest-handoffs-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let rest_note = "its owner rested-seat rests on the-owner's order; lead-a is its project lead";
        let mk = |id: &str, rev: usize, ev: &str, by: &str, owner: &str, note: &str| {
            serde_json::json!({
                "id": id, "kind": "task", "state": "open", "owner": owner,
                "at": 1_700_000_000.0 + rev as f64, "created": 1_700_000_000.0,
                "rev": rev, "ev": ev, "by": by, "note": note,
            })
        };
        let mut lines = String::new();
        for row in [
            mk("task/1", 1, "add", "rested-seat", "rested-seat", ""),
            mk("task/1", 2, "handoff", "fleetd", "lead-a", rest_note),
            mk("task/1", 3, "comment", "lead-a", "lead-a", "comment after rest"),
            mk("task/2", 1, "add", "other", "other", ""),
            mk("task/2", 2, "comment", "other", "other", "c1"),
            mk("task/2", 3, "comment", "other", "other", "c2"),
            mk("task/2", 4, "comment", "other", "other", "c3"),
        ] {
            lines.push_str(&serde_json::to_string(&row).unwrap());
            lines.push('\n');
        }
        std::fs::write(dir.join("follow.jsonl"), &lines).unwrap();
        // Force task/1's history index to evict (cap 4 rows -> task/1's 3 slots evicted while task/2 keeps its 4).
        std::fs::write(
            dir.join("settings.json"),
            r#"{"tasks.record_history_max_rows": 4, "tasks.record_history_max_bytes": 1048576}"#,
        )
        .unwrap();

        let mut rec = Record::open(&dir, Settings::load(&dir).unwrap()).unwrap();
        assert!(rec.history("task/1").is_err(), "task/1 history must be evicted under cap 4");
        let got: BTreeMap<String, (String, String)> = rec
            .rest_handoffs()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        assert_eq!(
            got.get("task/1"),
            Some(&("rested-seat".to_owned(), "lead-a".to_owned())),
            "rest_handoffs must survive history eviction"
        );
        assert!(!got.contains_key("task/2"));

        // Truncate/compact ledger to a shorter file where task/1 has only `add` (no rest handoff):
        // fold_tail must reset Fold and clear stale rest_handoffs.
        let compacted = format!("{}\n", serde_json::to_string(&mk("task/1", 1, "add", "rested-seat", "rested-seat", "")).unwrap());
        std::fs::write(dir.join("follow.jsonl"), compacted).unwrap();
        rec.refresh().unwrap();
        assert_eq!(rec.rest_handoffs().count(), 0, "compaction/reset must clear stale rest_handoffs");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
