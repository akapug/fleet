
use crate::fence::{self, Doc, Fence, Point};
pub use crate::ledger::Row;
use crate::ledger::{Fault, Ledger, Stand};
use crate::settings::Settings;
use fleetd_infra::intent::PRIORITIES;
use fleetd_infra::crypto::Sha256Running;
use fleetd_infra::fs::{open_no_follow, LockGuard};
use fleetd_infra::owner_wait::{self, Written};
use fleetd_infra::peer::effective_uid as euid;
use fleetd_infra::taskid::own_id;
pub use fleetd_infra::taskid::{normalize_id, num_id, row_id};
use fleetd_infra::checkpoint::{self, Cursor};
use serde::{Deserialize, Serialize};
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

/// Whether a row is closed, in either record's word: a native row's `state`, or a routed row's `status`, which has no state.
pub fn closed(row: &Row) -> bool {
    match s(row, "state") {
        "" => !matches!(s(row, "status"), "" | "open" | "in_progress"),
        state => CLOSED.contains(&state),
    }
}

/// The stamp that counts toward an answer: the row's own last event, but a machine's proof is no one's act, so under
/// it the act it replaced stands (none on a proof written before the act was kept). A stand-down is read apart.
pub(crate) fn answer_stamp(row: &Row) -> Option<&Row> {
    match s(row, "ev") {
        "standdown" => None,
        "observed" => match row.get("observed").and_then(Value::as_object) {
            Some(o) if s(o, "rank") == "measured" => o.get("prior_act").and_then(Value::as_object),
            _ => Some(row),
        },
        _ => Some(row),
    }
}

/// What a write expects of the record it replaces: none (a new id), or exactly this row.
pub enum Expect<'a> { Absent, Row(&'a Row) }

/// Compact byte-offset index for one history row in the append-only ledger (zero heap strings).
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(into = "(u64, Option<f64>, u32)", from = "(u64, Option<f64>, u32)")]
struct HistorySlot { offset: u64, at: f64, len: u32 }

/// A row with no time is the same row again.
impl PartialEq for HistorySlot {
    fn eq(&self, other: &Self) -> bool {
        (self.offset, self.len) == (other.offset, other.len) && (self.at == other.at || self.at.is_nan() && other.at.is_nan())
    }
}

/// As it is written down: JSON has no NaN, so a row with no time writes null.
impl From<HistorySlot> for (u64, Option<f64>, u32) {
    fn from(s: HistorySlot) -> Self { (s.offset, Some(s.at).filter(|at| !at.is_nan()), s.len) }
}

impl From<(u64, Option<f64>, u32)> for HistorySlot {
    fn from((offset, at, len): (u64, Option<f64>, u32)) -> Self { HistorySlot { offset, at: at.unwrap_or(f64::NAN), len } }
}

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

/// Fields kept hot in RAM for a closed (`done` / `abandoned`) native record row: everything bulk scans
/// (`Record::records`, `Record::items`, `duetruth::offer`, `legacy::pick`, `union::current_with_native`,
/// `verbs::list`, `never_ship::row_in`, `open_children`, `secondtime::all_matters`, `owner/findings`,
/// console `/due-truth`, scoreboard `reask_days`) read without touching disk. Heavy prose (`comments`,
/// `note`, `next`, `observed`, `closed.why`, `criteria`, `refs`, `placed`, etc.) stays on its ledger line
/// and rehydrates via [`Record::full`].
const CLOSED_HOT_FIELDS: &[&str] = &[
    "id", "kind", "state", "status", "owner", "title",
    "about", "project", "priority", "created", "at", "ts",
    "intent", "criteria_goal", "continued_as", "continues", "parent",
    "close_proposal", "closed_on_word", "labels", "p0_because", "scope",
    "second_time", "reasks", "reask_days", "due_truth", "scale_task",
    "review_finding_key", "after_freed", "after_begun",
    "reopened_wrong_end", "wrong_end_reopens",
];

fn has_friction_cause_ref(row: &Row) -> bool {
    row.get("refs")
        .and_then(Value::as_array)
        .is_some_and(|refs| refs.iter().filter_map(Value::as_str).any(|r| r.starts_with("friction-cause:")))
}

pub(crate) fn has_owner_word_ref(row: &Row) -> bool {
    const PREFIXES: &[&str] = &[
        "owner:", "owner-words:", "owner_words:", "owner-record:", "owner_record:",
        "owner-directive:", "owner_directive:",
    ];
    row.get("refs").and_then(Value::as_array).is_some_and(|refs| {
        refs.iter().filter_map(Value::as_str).any(|r| {
            let low = r.to_ascii_lowercase();
            PREFIXES.iter().any(|p| low.starts_with(p))
        })
    })
}

/// Slim a closed native row down to its hot header fields. Nested `closed` is kept whole only for the small
/// set of friction-cause and owner-word rows (`fleetd-hooks` scans `refs` + `closed.why`), else only its numeric
/// `at` when it differs from the flat `at` fallback; `landed` keeps only `{ts, due_truth}` when stamped.
fn slim_closed_row(row: &Row) -> Row {
    let mut out = Row::new();
    for &key in CLOSED_HOT_FIELDS {
        if let Some(val) = row.get(key).filter(|v| !v.is_null()) {
            out.insert(key.to_owned(), val.clone());
        }
    }
    if has_friction_cause_ref(row) || has_owner_word_ref(row) {
        if let Some(refs) = row.get("refs") {
            out.insert("refs".into(), refs.clone());
        }
        if let Some(closed_val) = row.get("closed").filter(|v| !v.is_null()) {
            out.insert("closed".into(), closed_val.clone());
        }
        if let Some(commit) = row.get("closed_commit").filter(|v| !v.is_null()) {
            out.insert("closed_commit".into(), commit.clone());
        }
    } else {
        if row.get("second_time").is_some_and(|v| !v.is_null()) {
            if let Some(refs) = row.get("refs") {
                out.insert("refs".into(), refs.clone());
            }
        }
        let row_at = f(row, "at");
        let closed_at = row.get("closed").and_then(|c| c.get("at")).and_then(Value::as_f64);
        let owed_look = row
            .get("closed")
            .and_then(|c| c.get("look"))
            .filter(|l| l.get("state").and_then(Value::as_str) == Some(crate::close_proposal::ENDED_LOOK_OWED));
        // A `closed` kept for its look must keep its `at` too: `duetruth::closed_at` falls back to the row's own only
        // where there is no `closed` at all.
        let keep_at = closed_at.filter(|cat| owed_look.is_some() || row_at != Some(*cat));
        if keep_at.is_some() || owed_look.is_some() {
            let mut closed_min = Row::new();
            if let Some(cat) = keep_at {
                closed_min.insert("at".into(), Value::from(cat));
            }
            if let Some(look) = owed_look {
                closed_min.insert("look".into(), look.clone());
            }
            out.insert("closed".into(), Value::Object(closed_min));
        }
    }
    if let Some(landed) = row.get("landed").and_then(Value::as_object) {
        if let Some(dt) = landed.get("due_truth").filter(|v| v.is_object()) {
            let mut landed_min = Row::new();
            if let Some(ts) = landed.get("ts") {
                landed_min.insert("ts".into(), ts.clone());
            }
            landed_min.insert("due_truth".into(), dt.clone());
            out.insert("landed".into(), Value::Object(landed_min));
        }
    }
    out
}

#[derive(Default, PartialEq, Serialize, Deserialize)]
struct Fold {
    records: HashMap<String, Row>,
    /// On-disk byte slice for closed rows slimmed in `records`; absent for open or un-slimmed rows.
    #[serde(default)]
    cold: HashMap<String, crate::union::ColdLoc>,
    /// Pre-formatted 36-char `verbs::next_cell` display string for cold-slimmed closed rows whose
    /// `next` was non-empty, so plain-text `fab task list --all` never rehydrates cold rows from disk.
    #[serde(default)]
    cold_next: HashMap<String, String>,
    /// Latest-first is never evicted; history slots are (oldest first per id), bounded by
    /// `RECORD_HISTORY_MAX_ROWS`/`_max_bytes` — `bound_history` evicts oldest-offset first.
    history: HashMap<String, VecDeque<HistorySlot>>,
    /// The ids any row of which carried the door's claim record (`placed`): the rows the placement book follows.
    #[serde(serialize_with = "in_order")]
    placed: HashSet<String>,
    claimed_at: HashMap<String, f64>,
    /// When each open row's card last read differently (`owner_wait::written`).
    card_at: HashMap<String, Written>,
    reports: HashMap<String, (String, String)>,
    /// Active sweep ordered-rest hand-offs (`id -> (from_seat, to_lead)`), updated incrementally on every
    /// custody revision (`handoff::is_custody_ev`) so `handoff::return_rested_rows` never re-reads
    /// `follow.jsonl` history slots from disk.
    rest_handoffs: HashMap<String, (String, String)>,
    /// Ids whose history index lost slots to the record history bounds: their history can never be answered
    /// whole again, so `history`/`history_between` refuse them by name rather than serve a short one.
    #[serde(serialize_with = "in_order")]
    history_evicted: HashSet<String>,
    /// The oldest retained slot of each id with history, keyed by its ledger offset: `bound_history`'s
    /// global oldest-first eviction order (offsets are unique — one row, one byte range).
    history_fronts: BTreeMap<u64, String>,
    /// Retained history slots across every id, and the estimated heap bytes of the whole history index
    /// (`bound_history`'s two running totals, so enforcement is O(log ids) per evicted slot, not a re-walk).
    history_slots: usize,
    history_bytes: usize,
    #[serde(default)]
    makers: HashMap<String, String>,
    unread: u64,
}

/// One fold is written one way, whichever process writes it ([`fold_code`] compares by it).
fn in_order<S: serde::Serializer>(ids: &HashSet<String>, to: S) -> Result<S::Ok, S::Error> {
    ids.iter().collect::<std::collections::BTreeSet<_>>().serialize(to)
}

/// `RECORD_HISTORY_MAX_ROWS` and `RECORD_HISTORY_MAX_BYTES`.
type Limits = (usize, usize);

impl Fold {
    /// One complete line: its row, or None where it is none.
    fn take(&mut self, row: Option<Row>, offset: u64, size: usize, limits: Limits) {
        match row {
            Some(row) => self.fold_row(row, offset, size, limits),
            None => self.unread += 1,
        }
    }

    fn fold_row(&mut self, row: Row, offset: u64, size: usize, limits: Limits) {
        let Some(id) = row.get("id").and_then(Value::as_str).map(str::to_owned) else { self.unread += 1; return };
        if !["task", "goal"].contains(&s(&row, "kind")) || !STATES.contains(&s(&row, "state")) { self.unread += 1; return }
        if matches!(s(&row, "ev"), "report-add" | "report-count") {
            let event = row.get("report_event");
            let key = event.and_then(|e| e.get("key")).and_then(Value::as_str);
            let request = event.and_then(|e| e.get("request")).and_then(Value::as_str)
                .filter(|r| r.len() == 64 && r.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
            let (Some(key), Some(request)) = (key, request) else { self.unread += 1; return };
            self.reports.insert(key.to_owned(), (id.clone(), request.to_owned()));
        }
        // The history index is bounded (RECORD_HISTORY_MAX_ROWS/_BYTES): once an id has been
        // evicted, `history()`/`history_between()` permanently refuse it, so subsequent rows on it skip
        // the history index completely rather than accumulating dead slots that starve healthy ids. The
        // `records` map below is untouched (latest row per id is required, never evicted).
        if !self.history_evicted.contains(&id) {
            let slot = HistorySlot { offset, at: f(&row, "at").unwrap_or(f64::NAN), len: u32::try_from(size).unwrap_or(u32::MAX) };
            if let Some(slots) = self.history.get_mut(&id) {
                slots.push_back(slot);
                self.history_slots += 1;
                self.history_bytes += HISTORY_SLOT_BYTES;
            } else {
                let key = id.clone();
                let front_id = id.clone();
                let added = HISTORY_SLOT_BYTES + key.capacity() + HISTORY_ENTRY_BYTES + HISTORY_FRONT_BYTES + front_id.capacity();
                let mut slots = VecDeque::with_capacity(1);
                slots.push_back(slot);
                self.history.insert(key, slots);
                self.history_fronts.insert(slot.offset, front_id);
                self.history_slots += 1;
                self.history_bytes += added;
            }
            self.bound_history(limits);
        }
        if row.get("placed").is_some_and(Value::is_object) { self.placed.insert(id.clone()); }
        if let Some(at) = claim_epoch(&row, self.records.get(&id)) { self.claimed_at.insert(id.clone(), at); }
        if crate::handoff::is_custody_ev(s(&row, "ev")) {
            if let Some((seat, lead)) = crate::handoff::sweep_rest_handoff(&row) {
                self.rest_handoffs.insert(id.clone(), (seat.to_owned(), lead.to_owned()));
            } else {
                self.rest_handoffs.remove(&id);
            }
        }
        if s(&row, "ev") == "add" || !self.makers.contains_key(&id) {
            let by = s(&row, "by").trim();
            if !by.is_empty() {
                self.makers.insert(id.clone(), by.to_owned());
            }
        }
        if closed(&row) {
            self.card_at.remove(&id);
            let status_open = status_word(&row).is_some_and(|w| OPEN_STATUSES.contains(&w));
            let is_goal = s(&row, "kind") == "goal" || id.starts_with("goal/");
            if !status_open && !is_goal {
                if let Ok(len) = u32::try_from(size) {
                    let slim = slim_closed_row(&row);
                    let next = crate::verbs::next_cell(&row);
                    if next != "-" {
                        self.cold_next.insert(id.clone(), next);
                    } else {
                        self.cold_next.remove(&id);
                    }
                    self.cold.insert(id.clone(), crate::union::ColdLoc { offset, len });
                    self.records.insert(id, slim);
                    return;
                }
            }
        } else {
            let before = self.records.get(&id).zip(self.card_at.get(&id));
            let card_at = owner_wait::written(&row, before);
            self.card_at.insert(id.clone(), card_at);
        }
        self.cold.remove(&id);
        self.cold_next.remove(&id);
        self.records.insert(id, row);
    }

    /// Evict the oldest-offset history ids until the index is back under both bounds
    /// (`RECORD_HISTORY_MAX_ROWS` slots, `RECORD_HISTORY_MAX_BYTES` estimated heap bytes).
    /// `history_fronts` holds each id's oldest retained slot, so the global oldest is one `pop_first`;
    /// once an id is chosen for eviction, its history can never be answered whole again, so its entire
    /// `VecDeque` is dropped from `history` immediately (releasing all of its dead slots and key/entry
    /// bytes at once) and it joins `history_evicted` (accounting its evicted-id entry bytes).
    fn bound_history(&mut self, limits: Limits) {
        while self.history_slots > limits.0
            || self.history_bytes > limits.1
        {
            let Some((offset, front_id)) = self.history_fronts.pop_first() else { break };
            self.history_bytes = self.history_bytes.saturating_sub(HISTORY_FRONT_BYTES + front_id.capacity());
            if self.history.get(&front_id).and_then(|slots| slots.front()).map(|slot| slot.offset) != Some(offset) {
                // Stale front entry (cannot arise under the one-entry-per-id invariant); skip without double-evicting.
                continue;
            }
            let Some((key, slots)) = self.history.remove_entry(&front_id) else { continue };
            let dropped = slots.len();
            self.history_slots = self.history_slots.saturating_sub(dropped);
            self.history_bytes = self
                .history_bytes
                .saturating_sub(dropped.saturating_mul(HISTORY_SLOT_BYTES) + key.capacity() + HISTORY_ENTRY_BYTES);
            let evicted_bytes = HISTORY_EVICTED_BYTES + key.capacity();
            if self.history_evicted.insert(key) {
                self.history_bytes += evicted_bytes;
            }
        }
    }
}

/// What a start goes on from instead of reading the record whole: the fold, where it stands in its ledger, and what it was
/// made under. A row's folded words, owners and secrets are the ledger's own, so the file is as private as it is (0600).
#[derive(Serialize, Deserialize)]
struct Kept<F, S> {
    code: String,
    limits: Limits,
    stand: S,
    fold: F,
}

/// The digest of the program that folds a record: the whole text of each file with a part in it, and what it makes of
/// [`SAMPLE`]. Another program's fold is not gone on from; the record is read whole. A file missing here shows at the next
/// [`crate::union::Proof`], which folds the record again.
fn fold_code() -> &'static str {
    static CODE: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        fleetd_infra::crypto::digest_of_each([
            include_str!("record.rs"), include_str!("handoff.rs"), include_str!("../../fleetd-infra/src/owner_wait.rs"),
            include_str!("../../fleetd-infra/src/json.rs"), &sample_fold(),
            // What a kept `Stand` is judged by (fleetd_infra::ledger), so its change names another file too.
            include_str!("../../fleetd-infra/src/ledger.rs"), include_str!("../../fleetd-infra/src/fs/chain.rs"),
            include_str!("../../fleetd-infra/src/crypto.rs"),
        ])
    });
    &CODE
}

fn sample_fold() -> String {
    let mut fold = Fold::default();
    for (n, line) in SAMPLE.lines().enumerate() {
        fold.take(fleetd_infra::json::decode::<Row>(line.as_bytes()).ok(), n as u64 * 1000, line.len(), (6, 1 << 20));
    }
    serde_json::to_value(&fold).ok().and_then(|v| fleetd_infra::json::encode_compact_sorted(&v).ok()).unwrap_or_default()
}

/// Rows of every kind the fold tells apart: words that change and stay, each owner's mark, a claim, an owner that is none, a
/// swept hand-off and its end, a placement, a report, a goal, both closes, rows no fold takes, and more history than fits.
const SAMPLE: &str = include_str!("record_sample.jsonl");

/// Where this program keeps the record's fold, beside the union's (`crate::union::checkpoint_path`). One file for
/// each [`fold_code`]: the machine runs programs of several versions at once, and on one shared file each refused
/// the others' fold, read the record whole and wrote over it in turn.
pub(crate) fn checkpoint_path(root: &Path, ledger: &Path) -> PathBuf {
    root.join(".state/folds").join(format!("{}-{}.ckpt", checkpoint_stem(ledger), &fold_code()[..12]))
}

fn checkpoint_stem(ledger: &Path) -> String {
    let digest = fleetd_infra::crypto::sha256_hex(ledger.to_string_lossy().as_bytes());
    format!("task-record-{}", &digest[..12])
}

/// How long the fold of a program nothing has saved for stays: a version still running saves its own far sooner.
const OTHER_FOLD_KEPT: std::time::Duration = std::time::Duration::from_secs(86_400);

/// How long a reader waits for the one that reads the record whole before it reads for itself (a whole read took 7 s).
const WHOLE_READ_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Drop only stale versioned folds of this ledger. Never unlink a lock: even a waiter may have its inode open.
pub(crate) fn sweep_other_folds(own: &Path, stem: &str) {
    let prefix = format!("{stem}-");
    let Some(entries) = own.parent().and_then(|dir| std::fs::read_dir(dir).ok()) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(code) = path.file_name().and_then(|n| n.to_str())
            .and_then(|n| n.strip_prefix(&prefix)?.strip_suffix(".ckpt")) else { continue };
        if path == own || code.len() != 12 || !code.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            continue;
        }
        let stale = || std::fs::symlink_metadata(&path).ok().filter(|m| m.is_file())
            .and_then(|m| m.modified().ok()?.elapsed().ok()).is_some_and(|age| age > OTHER_FOLD_KEPT);
        if !stale() { continue; }
        // Nonblocking exclusive on the existing turn only. A save may have replaced the file since the scan.
        let Ok(_turn) = LockGuard::try_existing(&path.with_extension("lock")) else { continue };
        if stale() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The turn to read a ledger whole for `checkpoint`, held across programs, and whether it was waited for: no guard where
/// no lock is had, and the reader reads anyway. A reader that waited and then finds nothing kept lets the turn go: the one
/// before it could not save (an unread line, a fault), and readers in a queue would each only hold up the next.
pub(crate) fn whole_read_turn(checkpoint: &Path) -> (Option<LockGuard>, bool) {
    if checkpoint.parent().is_none_or(|dir| fleetd_infra::fs::create_private_dirs(dir).is_err()) { return (None, false); }
    let lock = checkpoint.with_extension("lock");
    match LockGuard::try_exclusive(&lock) {
        Ok(turn) => (Some(turn), false),
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
            at(checkpoint, "waits");
            let deadline = std::time::Instant::now() + WHOLE_READ_WAIT;
            (LockGuard::exclusive_until(&lock, deadline, std::time::Duration::from_millis(50)).ok(), true)
        }
        Err(_) => (None, false),
    }
}

/// Where a test watches a reader of one checkpoint go by: it `waits` for the turn, it `reads` the record whole.
#[cfg(test)]
type Watch = (PathBuf, std::sync::Arc<dyn Fn(&str) + Send + Sync>);
#[cfg(test)]
static AT: std::sync::Mutex<Option<Watch>> = std::sync::Mutex::new(None);

fn at(_checkpoint: &Path, _step: &str) {
    #[cfg(test)]
    {
        let watch = AT.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some((_, seen)) = watch.filter(|(path, _)| path == _checkpoint) { seen(_step) }
    }
}

/// A record's fold as [`Record::kept`] hands it out, to be written outside the record mutex.
pub(crate) struct Keep {
    ledger: PathBuf,
    path: PathBuf,
    cursor: Cursor,
    payload: Vec<u8>,
    at: (u64, u64),
}

impl Keep {
    /// An independent save never waits for a reader or sweep. On contention leave the offset due for retry.
    pub(crate) fn write(&self) -> Result<usize, String> {
        let turn = LockGuard::try_exclusive(&self.path.with_extension("lock")).map_err(|e| format!("checkpoint turn: {e}"))?;
        self.write_in_turn(&turn)
    }

    fn write_in_turn(&self, _turn: &LockGuard) -> Result<usize, String> {
        let written = checkpoint::save(&self.path, "fleetd-tasks", std::slice::from_ref(&self.cursor), &self.payload)?;
        sweep_other_folds(&self.path, &checkpoint_stem(&self.ledger));
        Ok(written)
    }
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
    /// When the ledger was last read whole, as the checkpoint on disk says it.
    checkpoint_whole: Option<u64>,
    /// How this record was opened: the seconds a whole read of it takes, spared, or why it was read whole.
    pub(crate) stood: Result<f64, String>,
    /// How long that took.
    pub(crate) opened_s: f64,
    /// What the writes since the last drain lifted ([`crate::resident::after::lifted_by`]) or made ready
    /// ([`crate::resident::after::ready_for`]), event and seat, for `Folds` to post.
    pub(crate) lifted: std::collections::BTreeSet<(&'static str, String)>,
}

impl Record {
    /// A fold kept by an earlier process is gone on from where [`Stand`] and its program allow, and its fence then proves
    /// it as it proves any read: one that does not hold, for whatever reason, leaves the record to be read whole.
    pub fn open(root: &Path, settings: Settings) -> Result<Record, String> {
        let began = std::time::Instant::now();
        let mut record = Self::opened(root, settings)?;
        // The witness serves a later start: one that cannot be written now (a full disk) closes no record that reads.
        if let Err(why) = record.remember_volume() { eprintln!("fleetd: task record: its volume was not noted ({why})"); }
        record.opened_s = began.elapsed().as_secs_f64();
        Ok(record)
    }

    /// Upgrade an old committed fence only after the ordinary open has verified both the fold and
    /// custody. A competing writer owns its own next fence; never wait on a lock held by a caller.
    fn remember_volume(&mut self) -> Result<(), String> {
        let path = self.ledger.path();
        let Some(proved) = self.proved_id else { return Ok(()) };
        let Some(doc) = self.fence.read()? else { return Ok(()) };
        if doc.pending.is_some() || doc.raw.get("volume").is_some() || doc.raw.get("chain_head").is_some()
            || doc.after.identity != proved || doc.after.offset != self.ledger.offset() || doc.after.sha256 != self.ledger.digest_hex() {
            return Ok(());
        }
        let Ok(_guard) = fleetd_infra::fs::chain::lock(path, std::time::Instant::now(), self.settings.ledger.lock_poll) else { return Ok(()) };
        let file = open_no_follow(path, OpenOptions::new().read(true), true).map_err(|e| e.to_string())?;
        let meta = file.metadata().map_err(|e| e.to_string())?;
        let Some(volume) = fleetd_infra::fs::chain::volume_id(&file) else { return Ok(()) };
        let Some(head) = self.ledger.chain_head(&meta) else { return Ok(()) };
        let mut next = doc.raw.clone();
        next["volume"] = Value::from(volume);
        next["chain_head"] = Value::from(head);
        self.fence.publish(&doc, path, proved, &next)
    }

    /// native-only: the custody fence and append chain bind the native ledger, not the routed union.
    fn opened(root: &Path, settings: Settings) -> Result<Record, String> {
        let path = root.join(&settings.ledger_file);
        Fence::remount(&path, settings.ledger.lock_wait, settings.ledger.lock_poll)?;
        let why = match Self::standing(root, &path, &settings) {
            Ok(record) => return Ok(record),
            Err(why) => why,
        };
        // One reader reads it whole and saves at once; the rest wait here and take what it saved.
        let checkpoint = checkpoint_path(root, &path);
        let (turn, waited) = whole_read_turn(&checkpoint);
        if let Ok(record) = Self::standing(root, &path, &settings) { return Ok(record); }
        let turn = turn.filter(|_| !waited);
        at(&checkpoint, "reads");
        let ledger = Ledger::open(path.clone(), settings.ledger).map_err(|f| said(&path, f))?;
        let mut record = Self::over(root, &path, settings, ledger, Fold::default(), Err(why))?;
        let Some(turn) = turn else { return Ok(record) };
        if let Some(keep) = record.kept(false) {
            match keep.write_in_turn(&turn) {
                Ok(_) => record.written(&keep),
                Err(why) => eprintln!("fleetd: task record: its fold was not kept ({why})"),
            }
        }
        Ok(record)
    }

    fn over(root: &Path, path: &Path, settings: Settings, ledger: Ledger, fold: Fold, stood: Result<f64, String>) -> Result<Record, String> {
        let kept = stood.is_ok();
        let mut record = Record {
            root: root.to_path_buf(), fence: Fence::of(path)?, proved_id: None, fold, generation: 0,
            checkpoint_offset: if kept { ledger.offset() } else { 0 },
            checkpoint_whole: ledger.whole().filter(|_| kept).map(|w| w.at),
            stood, opened_s: 0.0, lifted: Default::default(), ledger, settings,
        };
        record.refresh()?;
        Ok(record)
    }

    fn standing(root: &Path, path: &Path, settings: &Settings) -> Result<Record, String> {
        let kept = checkpoint::load(&checkpoint_path(root, path))?;
        let doc: Kept<Fold, Stand> = fleetd_infra::json::decode(&kept.payload).map_err(|e| format!("another shape: {e}"))?;
        if doc.code != fold_code() { return Err("another program folded it".into()); }
        if doc.limits != Self::limits_of(settings) { return Err("the history bounds changed".into()); }
        let ledger = Ledger::open_standing(path.to_path_buf(), settings.ledger, doc.stand)?;
        let whole_s = ledger.whole().map_or(0.0, |w| w.took_s);
        Self::over(root, path, settings.clone(), ledger, doc.fold, Ok(whole_s))
    }

    fn limits_of(settings: &Settings) -> Limits { (settings.record_history_max_rows, settings.record_history_max_bytes) }
    fn limits(&self) -> Limits { Self::limits_of(&self.settings) }

    /// The fold for the next start, once it is worth writing: the ledger gained `follow.fold_checkpoint_tail_bytes`, or was
    /// read whole again, or `at_stop` it moved at all. None for a record that does not read, or that no proof covers.
    pub(crate) fn kept(&mut self, at_stop: bool) -> Option<Keep> {
        let now = self.ledger.whole().map(|w| w.at);
        let moved = self.ledger.offset() != self.checkpoint_offset;
        if !(self.should_checkpoint(self.checkpoint_offset) || self.ledger.offset() > 0 && now != self.checkpoint_whole || at_stop && moved) { return None; }
        // A record that never grew to one checkpoint's worth is read whole faster than one is kept.
        if self.ledger.offset() < self.settings.follow_fold_checkpoint_tail_bytes { return None; }
        self.refresh().ok()?;
        let stand = self.ledger.stand().filter(|_| self.fold.unread == 0)?;
        let path = self.ledger.path();
        let cursor = Cursor {
            path: path.to_string_lossy().into_owned(), identity: meta_id(path)?.to_vec(),
            offset: stand.offset(), sha256: Some(self.ledger.digest_hex()),
        };
        let at = (stand.offset(), stand.whole().at);
        let doc = Kept { code: fold_code().into(), limits: self.limits(), stand, fold: &self.fold };
        Some(Keep { ledger: path.to_path_buf(), path: checkpoint_path(&self.root, path), cursor, payload: fleetd_infra::json::encode(&doc).ok()?, at })
    }

    /// Whether a fold of this record is on disk, as far as this one knows.
    pub(crate) fn saved(&self) -> bool { self.checkpoint_offset > 0 }

    /// `keep` is on disk.
    pub(crate) fn written(&mut self, keep: &Keep) {
        self.checkpoint_offset = keep.at.0;
        self.checkpoint_whole = Some(keep.at.1);
    }

    /// The ledger to read whole again beside this reader, once its last whole read is `limit` old.
    pub(crate) fn aged(&self, limit: std::time::Duration) -> Option<crate::union::Proof> { crate::union::Proof::of(&self.ledger, limit) }

    /// Read and fold it whole again with no lock held, then judge the record of `slot` by it: its proof is new, or, for one
    /// that does not prove or folds to other rows, it is let go. -> whether it was.
    pub(crate) fn prove(slot: &std::sync::Mutex<Option<Record>>, proof: &crate::union::Proof, settings: &Settings) -> Result<bool, String> {
        let (mut fold, limits) = (Fold::default(), Self::limits_of(settings));
        let mut take = |row: Option<Row>, offset, size| fold.take(row, offset, size, limits);
        let again = proof.again(settings.ledger, &mut take)?;
        let mut held = slot.lock().unwrap_or_else(|e| e.into_inner());
        let Some(record) = held.as_mut().filter(|r| r.ledger.key() == Some(proof.key)) else { return Ok(false) };
        if let Some((whole, mut run)) = again {
            // Bounds that changed meanwhile make another history of the same rows: the next round asks again.
            if limits != record.limits() || !proof.caught_up(&record.ledger, &mut run, &mut take) { return Ok(false); }
            if fold == record.fold {
                record.ledger.proved_again(proof.key, whole);
                return Ok(false);
            }
            proof.say(crate::union::OTHER_FOLD);
        }
        *held = None;
        Ok(true)
    }

    pub fn path(&self) -> &Path { self.ledger.path() }

    pub fn reread(&mut self, mut settings: Settings) {
        settings.ledger_file = std::mem::take(&mut self.settings.ledger_file);
        self.ledger.set_bounds(settings.ledger);
        self.settings = settings;
        self.fold.bound_history(self.limits());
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
            return Err(reconcile_err("native custody pending", doc));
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
        let limits = self.limits();
        for ((row, offset), size) in tail.rows.into_iter().zip(tail.offsets).zip(tail.sizes) {
            self.fold.take(row, offset, size, limits);
        }
        Ok(())
    }

    /// The refusal an evicted id's history readers answer with: names the bound setting and says the
    /// ledger still retains every row, so the caller knows the history exists, just not through this index.
    fn history_evicted_err(&self, id: &str) -> String {
        format!("{id} history index evicted past its bound of rows or bytes; the ledger retains every row")
    }

    pub fn get(&self, id: &str) -> Option<&Row> { self.fold.records.get(id) }
    /// Whether `id`'s latest row is cold-slimmed on disk (closed row with prose kept on its ledger line).
    pub fn is_cold(&self, id: &str) -> bool { self.fold.cold.contains_key(id) }
    /// Pre-formatted `next` cell for a cold-slimmed closed row, or None when empty (`"-"`).
    pub fn cold_next(&self, id: &str) -> Option<&str> { self.fold.cold_next.get(id).map(String::as_str) }
    /// The complete latest row for `id`, rehydrating a cold-slimmed closed row from its ledger line on demand.
    pub fn full(&self, id: &str) -> Result<Option<Row>, String> {
        let Some(row) = self.fold.records.get(id) else { return Ok(None); };
        if let Some(loc) = self.fold.cold.get(id).copied() {
            return crate::union::read_cold_row(self.ledger.path(), loc, id).map(Some);
        }
        Ok(Some(row.clone()))
    }

    /// Rehydrate a batch of rows from `follow.jsonl` in a single open, sorted by file offset.
    pub(crate) fn full_batch(&self, ids: &[&str]) -> Result<Vec<Option<Row>>, String> {
        let mut out: Vec<Option<Row>> = vec![None; ids.len()];
        let mut cold_locs: Vec<(usize, crate::union::ColdLoc, &str)> = Vec::new();
        for (idx, &id) in ids.iter().enumerate() {
            let Some(row) = self.fold.records.get(id) else { continue };
            if let Some(loc) = self.fold.cold.get(id).copied() {
                cold_locs.push((idx, loc, id));
            } else {
                out[idx] = Some(row.clone());
            }
        }
        for (idx, full) in crate::union::read_cold_rows_from_file(self.ledger.path(), &cold_locs)? {
            out[idx] = Some(full);
        }
        Ok(out)
    }
    pub fn ids(&self) -> impl Iterator<Item = &String> { self.fold.records.keys() }
    pub fn records(&self) -> impl Iterator<Item = &Row> { self.fold.records.values() }

    pub fn unread(&self) -> u64 { self.fold.unread }

    pub fn ever_placed(&self) -> impl Iterator<Item = &String> { self.fold.placed.iter() }

    pub fn claimed_at(&self, id: &str) -> Option<f64> { self.fold.claimed_at.get(id).copied() }

    /// `row` with the time of its card beside it, as [`owner_wait::last_asked`] reads it. A row the record holds no time
    /// for, or a routed one, stays as it is.
    pub fn time_card(&self, row: &mut Row) {
        if s(row, "state").is_empty() { return; }
        if let Some(at) = self.fold.card_at.get(s(row, "id")).and_then(|at| *at) {
            row.insert(owner_wait::WRITTEN.into(), serde_json::json!(at));
        }
    }

    pub fn maker(&self, id: &str) -> Option<&str> {
        self.fold.makers.get(id).map(String::as_str)
    }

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
                "fleetd: the task record writer lock was held {:.1}s in one stretch (budget {budget_ms}ms); every writer waited on it",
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
        let current = self.full(&id)?;
        let admitted = match expect { Expect::Absent => current.is_none(), Expect::Row(expected) => current.as_ref() == Some(expected) };
        if !admitted { return Err(format!("{id} changed under this write; read it again")); }
        // Some writers (producer reports, placement, stamps, goals and the helper pool) only take the ledger
        // lock. Never acquire custody in reverse order here. An atomic read suffices: installing a prepared
        // receipt requires this ledger lock, held from the pre-row read through the custody replacement.
        let lifted = {
            use crate::resident::after::{lifted_by, ready_for, LIFTED, READY};
            let lifted = current.as_ref().and_then(|prev| lifted_by(prev, &row)).map(|seat| (LIFTED, seat));
            lifted.or_else(|| ready_for(current.as_ref(), &row).map(|seat| (READY, seat)))
        };
        let mut fitted = false;
        if let Some(prev) = current.as_ref() {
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
        self.lifted.extend(lifted);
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
        let mut committed = fence::committed(&after);
        let current = file.metadata().map_err(|e| format!("native task ledger stat: {e}"))?;
        if fence::identity(&current) != after.identity { return Err("native task changed during append; custody remains pending".into()); }
        if let (fleetd_infra::pyjson::PyJson::Object(fields), Some(volume), Some(head)) =
            (&mut committed, fleetd_infra::fs::chain::volume_id(&file), self.ledger.chain_head(&current)) {
            fields.push(("volume".into(), fleetd_infra::pyjson::PyJson::Int(volume.to_string())));
            fields.push(("chain_head".into(), fleetd_infra::pyjson::PyJson::str(&head)));
        }
        self.fence.save(&committed)?;
        Ok(())
    }
}

fn meta_key(path: &Path) -> Option<(u64, u64, u64)> { std::fs::symlink_metadata(path).ok().map(|m| (m.dev(), m.ino(), m.size())) }
fn meta_id(path: &Path) -> Option<[i64; 5]> { std::fs::symlink_metadata(path).map(|m| fence::identity(&m)).ok() }
fn reconcile_err(msg: &str, doc: &Doc) -> String { format!("{msg}; preserve the ledger and append chain for operator review; cursor {}", doc.token()) }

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
    match ledger_status(s(row, "state")).unwrap_or(s(row, "status")) { "open" => "open", "in_progress" => "in_progress", _ => "closed" }
}

pub fn status_word(row: &Row) -> Option<&str> {
    row.get("status").and_then(Value::as_str).or_else(|| ledger_status(s(row, "state")))
}

/// A row's state in the native record's words: its `state`, or a routed row's `status` as the state it means.
pub fn state_word(row: &Row) -> Option<&str> {
    match (s(row, "state"), s(row, "status")) {
        ("", "open") => Some("open"),
        ("", "in_progress") => Some("active"),
        ("", "closed") => Some("done"),
        ("", "archived") => Some("abandoned"),
        ("", _) => None,
        (state, _) => Some(state),
    }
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

pub use fleetd_seats::record::row_belongs_to;

pub const OPEN_STATUSES: [&str; 2] = ["open", "in_progress"];

pub const P0_UNSTATED: &str = "UNSTATED: the filer's own claim (no --owner-asked, no --p0-because)";

/// The labels that are a state of a row and never its rank, though `tasks.labels` may name them.
const UNRANKED_LABELS: [&str; 3] = [crate::settings::QA_LABEL, crate::settings::ROADMAP_LABEL, "small"];

pub type RankKey = (i64, (u8, String, u64, String));

pub fn rank_key(row: &Row, labels: &[String]) -> RankKey {
    let slot = row.get("labels").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str)
        .filter(|l| !UNRANKED_LABELS.contains(l))
        .filter_map(|l| labels.iter().position(|d| d == l)).min();
    let first = match slot {
        Some(slot) => -1 - slot as i64,
        None => {
            let mut got = row.get("priority").and_then(Value::as_str);
            if s(row, "p0_because") == P0_UNSTATED && got == Some(PRIORITIES[0]) {
                // A top-priority row filed on the filer's word alone orders one rank lower.
                got = Some(PRIORITIES[1]);
            }
            got.and_then(|g| PRIORITIES.iter().position(|p| *p == g)).unwrap_or(PRIORITIES.len()) as i64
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
        Fault::TooBig(cap) => format!("native task event exceeds the ledger cap ({cap} bytes)"),
        Fault::Open(e) => format!("follow-through ledger unwritable ({}): {e}", path.display()),
        Fault::Torn => "the task record ends in a torn row; recovery must complete it before an append".into(),
        Fault::Write(e) => format!("native task record refused the event: {e}"),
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

    /// The settings of `dir` with a history index small enough for a test to fill.
    fn bounded(dir: &Path, rows: usize, bytes: usize) -> Settings {
        let mut st = Settings::load(dir).unwrap();
        (st.record_history_max_rows, st.record_history_max_bytes) = (rows, bytes);
        st
    }

    /// The history index is bounded by `RECORD_HISTORY_MAX_ROWS`/`_max_bytes`. Past a cap the fold evicts oldest-offset
    /// slots first; an id that lost any refuses its history BY NAME — never a short one — while the record itself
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
        let open = |tag: &str, (rows, bytes): (usize, usize)| {
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
            let dir = std::env::temp_dir().join(format!("fleetd-record-history-bound-{tag}-{}-{nanos}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("follow.jsonl"), ledger_rows(&[("task/1", 8), ("task/2", 8)])).unwrap();
            let rec = Record::open(&dir, bounded(&dir, rows, bytes)).unwrap();
            (dir, rec)
        };

        // Over the row cap: 16 slots folded against a cap of 10 evicts task/1 wholesale (all 8 of its
        // now-unreadable slots dropped immediately), leaving task/2's 8 complete readable slots.
        let (dir, rec) = open("rows", (10, 1 << 20));
        assert_eq!(rec.fold.history_slots, 8, "evicting task/1 must drop all its dead slots, leaving only task/2's 8");
        assert!(rec.fold.history_evicted.contains("task/1"), "task/1 lost its oldest slots without being marked evicted");
        assert!(!rec.fold.history.contains_key("task/1"), "evicted task/1 must not retain dead slots in history");
        assert!(!rec.fold.history_evicted.contains("task/2"), "task/2's slots are all newer than the cap reach");
        let err = rec.history("task/1").expect_err("an evicted history answered short");
        assert!(err.contains("evicted past its bound") && err.contains("the ledger retains every row"), "{err}");
        let err = rec.history_between("task/1", 0.0, f64::MAX).expect_err("the windowed read must refuse too");
        assert!(err.contains("evicted past its bound"), "{err}");
        // task/2 retained whole answers as today; the records map never evicts.
        assert_eq!(rec.history("task/2").unwrap().len(), 8);
        assert_eq!(s(rec.get("task/1").unwrap(), "state"), "open");
        assert_eq!(rec.items(true).len(), 2);
        assert_eq!(rec.unread(), 0);
        let _ = std::fs::remove_dir_all(&dir);

        // Over the byte cap alone (rows cap high): 100 bytes is under one id's fixed index cost, so
        // every slot evicts as it lands and both histories refuse — the record still answers.
        let (dir, rec) = open("bytes", (100_000, 100));
        assert_eq!(rec.fold.history_slots, 0);
        assert!(rec.fold.history_evicted.contains("task/1") && rec.fold.history_evicted.contains("task/2"));
        assert!(rec.history("task/2").expect_err("byte-cap eviction answered a history").contains("evicted past its bound"));
        assert!(rec.get("task/1").is_some() && rec.items(true).len() == 2);
        let _ = std::fs::remove_dir_all(&dir);

        // Under both caps nothing evicts and history answers whole (the defaults' shape at small scale).
        let (dir, rec) = open("under", (crate::settings::RECORD_HISTORY_MAX_ROWS, crate::settings::RECORD_HISTORY_MAX_BYTES));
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
        let rec = Record::open(&dir, bounded(&dir, 6, 1048576)).unwrap();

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

    /// Lowering `RECORD_HISTORY_MAX_ROWS` or `RECORD_HISTORY_MAX_BYTES` via `Record::reread()`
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
        rec.reread(bounded(&dir, 10, 1048576));
        assert_eq!(rec.fold.history_slots, 8, "reread must trim history_slots under lowered max_rows immediately");
        assert!(rec.fold.history_evicted.contains("task/1"));
        assert!(!rec.fold.history.contains_key("task/1"));
        assert!(rec.history("task/1").is_err());
        assert_eq!(rec.history("task/2").unwrap().len(), 8);

        // Lower max_bytes without appending any ledger row: task/2 must also be trimmed immediately.
        rec.reread(bounded(&dir, 100000, 100));
        assert_eq!(rec.fold.history_slots, 0, "reread must trim history_slots under lowered max_bytes immediately");
        assert!(rec.fold.history.is_empty());
        assert!(rec.fold.history_fronts.is_empty());
        assert!(rec.fold.history_evicted.contains("task/2"));
        assert!(rec.fold.history_bytes > 0, "history_bytes must account for history_evicted entries");
        assert!(rec.history("task/2").is_err());
        assert!(rec.get("task/1").is_some() && rec.get("task/2").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: lost-data: a start that goes on from a kept fold must hold every row a whole read holds, and never bytes
    /// that another program, another boot, an old proof or a changed file stands for.
    #[test]
    fn a_kept_fold_is_the_whole_fold_and_nothing_else_is_gone_on_from() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("fleetd-record-kept-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut st = Settings::from_values(&serde_json::Map::new()).unwrap();
        st.follow_fold_checkpoint_tail_bytes = 0;
        let open = |st: &Settings| Record::open(&dir, st.clone());
        let fold = |r: &Record| serde_json::to_value(&r.fold).unwrap();
        let add = |r: &mut Record, line: &str| {
            let row: Row = fleetd_infra::json::decode(line.as_bytes()).unwrap();
            r.locked(|r| {
                let prev = r.get(s(&row, "id")).cloned();
                r.publish(row, prev.as_ref().map_or(Expect::Absent, Expect::Row))
            }).unwrap();
        };
        // Another process hashes its sets another way, as each set here does: the program's own digest must not see it.
        let (one, other) = (sample_fold(), sample_fold());
        assert!(one == other && one.contains(r#""history_evicted":["task/1","task/2","task/3","task/4"]"#), "{one}");
        let foldable: Vec<&str> = SAMPLE.lines().filter(|l| !["no digest", "note\",\"state", "nowhere"].iter().any(|w| l.contains(w)) && l.contains("\"id\"")).collect();
        let (early, late) = foldable.split_at(9);
        let mut live = open(&st).unwrap();
        for line in early { add(&mut live, line); }
        let keep = live.kept(false).expect("worth keeping");
        // A different program may still be saving yesterday's fold. Its lock must keep guarding the same name.
        let stem = checkpoint_stem(live.path());
        let other = keep.path.with_file_name(format!("{stem}-0123456789ab.ckpt"));
        let lock = other.with_extension("lock");
        let old = std::time::SystemTime::now() - OTHER_FOLD_KEPT - std::time::Duration::from_secs(10);
        std::fs::File::create(&other).unwrap().set_modified(old).unwrap();
        let turn = LockGuard::try_exclusive(&lock).unwrap();
        sweep_other_folds(&keep.path, &checkpoint_stem(live.path()));
        assert!(other.exists() && turn.names(&lock).unwrap(), "sweep broke another writer's turn");
        assert!(LockGuard::try_exclusive(&lock).is_err());
        std::fs::write(&other, b"new fold").unwrap();
        drop(turn);
        sweep_other_folds(&keep.path, &checkpoint_stem(live.path()));
        assert_eq!(std::fs::read(&other).unwrap(), b"new fold");
        std::fs::File::open(&other).unwrap().set_modified(old).unwrap();
        let lookalike = keep.path.with_file_name(format!("{stem}-my-notes.ckpt"));
        std::fs::File::create(&lookalike).unwrap().set_modified(old).unwrap();
        drop(LockGuard::try_exclusive(&lookalike.with_extension("lock")).unwrap());
        let own_turn = LockGuard::try_exclusive(&keep.path.with_extension("lock")).unwrap();
        assert!(keep.write().is_err(), "a background save ignored a busy turn");
        drop(own_turn);
        keep.write().unwrap();
        assert!(!other.exists() && lock.exists() && lookalike.exists(), "only the stale generated checkpoint goes");
        live.written(&keep);
        assert!(live.kept(true).is_none(), "nothing moved since");
        for line in late { add(&mut live, line); }

        // Gone on from, with the rows since: the same fold, word for word, and it still takes a write.
        let ckpt = checkpoint_path(&dir, live.path());
        let mut stood = open(&st).unwrap();
        assert!(stood.stood.is_ok(), "{:?}", stood.stood);
        assert_eq!(stood.ledger.verified_bytes(), stood.ledger.offset() - keep.at.0, "only the rows since are read");
        std::fs::remove_file(&ckpt).unwrap();
        let whole = open(&st).unwrap();
        assert!(whole.stood.is_err() && fold(&whole)["history_slots"].as_u64().unwrap() > 9);
        assert_eq!((fold(&stood), fold(&live)), (fold(&whole), fold(&whole)));
        add(&mut stood, r#"{"id":"task/20","kind":"task","state":"open","ev":"add","at":1700000100.5}"#);
        assert_eq!(fold(&open(&st).unwrap()), fold(&stood));

        // Every other hand, boot, age, bound or file is a whole read, and says why.
        let keep = stood.kept(true).unwrap();
        let doc: Value = serde_json::from_slice(&keep.payload).unwrap();
        let write = |doc: &Value| checkpoint::save(&ckpt, "t", &[], &serde_json::to_vec(doc).unwrap()).unwrap();
        for (at, value, why) in [
            ("/code", serde_json::json!("x"), "another program folded"), ("/stand/code", serde_json::json!("x"), "another program text"),
            ("/stand/boot", serde_json::json!("x"), "started again"), ("/stand/whole/at", serde_json::json!(1), "too old"),
            ("/stand/whole/at", serde_json::json!(u32::MAX), "too old"), ("/stand/seal/ino", serde_json::json!(1), "another file"),
            ("/stand/digest/2", serde_json::json!(0), "another shape"),
        ] {
            let mut doc = doc.clone();
            *doc.pointer_mut(at).unwrap() = value;
            write(&doc);
            let got = open(&st).unwrap();
            assert!(got.stood.as_ref().is_err_and(|e| e.contains(why)), "{at}: {:?}", got.stood);
            assert_eq!(fold(&got), fold(&stood), "{at}");
        }
        write(&doc);
        assert!(open(&st).unwrap().stood.is_ok());
        let rows = std::mem::replace(&mut st.record_history_max_rows, 3);
        assert!(open(&st).unwrap().stood.is_err_and(|e| e.contains("bounds")));
        st.record_history_max_rows = rows;

        // One byte of a row rewritten in place, the size as it was: the kept fold is not served over it, and the proof that
        // runs beside a reader finds it too.
        let path = stood.path().to_path_buf();
        let proof = crate::union::Proof::of(&stood.ledger, std::time::Duration::ZERO).unwrap();
        let again = || Ledger::prove_again(&proof.path, st.ledger, proof.offset, &proof.digest, proof.key).unwrap();
        assert!(again().is_some());
        // Beside the work: a record whose proof is old is proved again and stays; one that no longer proves is let go with
        // what was kept of it, so its readers hear what is wrong.
        let mut old = st.clone();
        old.ledger.stand_for = std::time::Duration::from_millis(2);
        let folds = crate::Folds::default();
        let held = || folds.record.lock().unwrap().as_ref().map(|r| r.stood.is_ok());
        write(&doc);
        folds.with_record(&dir, st.clone(), |_| Ok(())).unwrap();
        folds.prove_aged(&dir, &old);
        assert!(held() == Some(true) && ckpt.exists());
        // A fold that says other than the program makes of the same rows, whatever the digest of its text says, is let go too.
        let mut other = doc.clone();
        other["fold"]["claimed_at"]["task/none"] = serde_json::json!(1.5);
        write(&other);
        *folds.record.lock().unwrap() = None;
        folds.with_record(&dir, st.clone(), |r| { assert!(r.stood.is_ok(), "{:?}", r.stood); Ok(()) }).unwrap();
        folds.prove_aged(&dir, &old);
        assert!(held().is_none() && !ckpt.exists(), "another program's fold outlived the proof");
        folds.with_record(&dir, st.clone(), |_| Ok(())).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let at = bytes.windows(5).position(|w| w == b"first").unwrap() as u64;
        std::os::unix::fs::FileExt::write_all_at(&std::fs::OpenOptions::new().write(true).open(&path).unwrap(), b"F", at).unwrap();
        assert!(again().is_none());
        folds.prove_aged(&dir, &old);
        assert!(held().is_none() && !ckpt.exists());
        write(&doc);
        assert!(open(&st).is_err(), "a changed record is UNKNOWN, never the kept one");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn readers_of_a_new_version_read_the_record_whole_once() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("fleetd-record-once-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let st = Settings::from_values(&serde_json::Map::new()).unwrap();
        let mut writer = Record::open(&dir, st.clone()).unwrap();
        for n in 0..64 {
            let row = serde_json::json!({"id": "task/1", "kind": "task", "state": "open", "ev": "note", "at": 1_700_000_000 + n, "note": "x".repeat(32 << 10)});
            let row: Row = row.as_object().unwrap().clone();
            writer.locked(|r| {
                let prev = r.get("task/1").cloned();
                r.publish(row, prev.as_ref().map_or(Expect::Absent, Expect::Row))
            }).unwrap();
        }
        let size = std::fs::metadata(writer.path()).unwrap().len();
        // Another version's fold, where the one shared file stood.
        let digest = fleetd_infra::crypto::sha256_hex(writer.path().to_string_lossy().as_bytes());
        let shared = dir.join(".state/folds").join(format!("task-record-{}.ckpt", &digest[..12]));
        let another_version = || checkpoint::save(&shared, "t", &[], br#"{"code":"x","limits":[0,0],"stand":null,"fold":null}"#).unwrap();
        another_version();
        drop(writer);

        let rchar = || -> u64 {
            std::fs::read_to_string("/proc/thread-self/io").unwrap().lines()
                .find_map(|l| l.strip_prefix("rchar: ")?.parse().ok()).unwrap()
        };
        let start = std::sync::Barrier::new(6);
        let read: u64 = std::thread::scope(|scope| {
            let readers: Vec<_> = (0..6).map(|_| scope.spawn(|| {
                start.wait();
                let before = rchar();
                assert!(crate::Tasks::open(&dir).state_of("task/1").is_ok());
                rchar() - before
            })).collect();
            readers.into_iter().map(|r| r.join().unwrap()).sum()
        });
        eprintln!("MEASURED record-once: 6 readers read {read} B of a {size} B record");
        assert!(read > size / 2 && read < size * 3, "6 readers read {read} B of a {size} B record");

        // The other version saves again: this one's fold stands.
        another_version();
        let before = rchar();
        let again = Record::open(&dir, st.clone()).unwrap();
        assert!(again.stood.is_ok(), "{:?}", again.stood);
        assert!(rchar() - before < size / 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A record with an unread line is never kept. Whoever waited for the one reading it gets nothing by going on waiting in
    /// turn: the readers that queued read side by side, as they did before there was a turn.
    #[test]
    fn readers_of_a_record_that_cannot_be_kept_do_not_queue() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("fleetd-record-unkept-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let st = Settings::from_values(&serde_json::Map::new()).unwrap();
        // A record no fence covers, so an unread line is counted and read past (a fenced one is UNKNOWN to every reader).
        let path = dir.join(&st.ledger_file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let mut writer = Ledger::open(path.clone(), st.ledger).unwrap();
            let _held = writer.lock().unwrap();
            for n in 0..48 {
                let row = if n == 24 {
                    serde_json::json!({"note": "no id"})
                } else {
                    serde_json::json!({"id": "task/1", "kind": "task", "state": "open", "ev": "note", "at": 1_700_000_000 + n, "note": "x".repeat(32 << 10)})
                };
                writer.append(row.as_object().unwrap()).unwrap();
            }
        }
        let ckpt = checkpoint_path(&dir, &path);

        // (waiting, reading, one read alone), and the word that a count moved.
        let seen = std::sync::Arc::new((std::sync::Mutex::new((0, 0, false)), std::sync::Condvar::new()));
        let watch = std::sync::Arc::clone(&seen);
        // Stuck readers end this test by these waits running out, never a green one.
        let patience = std::time::Duration::from_secs(20);
        *AT.lock().unwrap() = Some((ckpt.clone(), std::sync::Arc::new(move |step: &str| {
            let (counts, moved) = &*watch;
            let mut now = counts.lock().unwrap();
            if step == "waits" { now.0 += 1; } else { now.1 += 1; }
            moved.notify_all();
            if step == "reads" {
                let (mut now, out) = moved.wait_timeout_while(now, patience, |n| n.1 < 5 && !n.2).unwrap();
                if out.timed_out() { now.2 = true; moved.notify_all(); }
            }
        })));
        // The first reader, held here by the test: it saves nothing.
        let first = whole_read_turn(&ckpt).0.unwrap();
        std::thread::scope(|scope| {
            let readers: Vec<_> = (0..5).map(|_| scope.spawn(|| Record::open(&dir, st.clone()).unwrap().stood.is_err())).collect();
            let (counts, moved) = &*seen;
            drop(moved.wait_timeout_while(counts.lock().unwrap(), patience, |n| n.0 < 5).unwrap());
            drop(first);
            assert!(readers.into_iter().all(|r| r.join().unwrap()), "each read it whole");
        });
        *AT.lock().unwrap() = None;
        let (waiting, reading, alone) = *seen.0.lock().unwrap();
        assert_eq!((waiting, reading), (5, 5));
        assert!(!alone, "a reader read while the others stood in line behind it");
        assert!(!ckpt.exists(), "a record with an unread line is not kept");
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
        let tasks = crate::Tasks::open(&dir);
        // 1. follow_fold_checkpoint_tail_bytes (1 MiB) bounds when a checkpoint is due.
        tasks
            .with_record(|rec| {
                assert!(!rec.should_checkpoint(0), "small ledger under 1 MiB tail should not checkpoint");
                let cur = rec.ledger.offset();
                assert!(!rec.should_checkpoint(cur), "unmoved fold never checkpoints");
                rec.settings.follow_fold_checkpoint_tail_bytes = 0;
                assert!(rec.should_checkpoint(0), "tail_bytes=0 checkpoints on any move");
                assert!(!rec.should_checkpoint(cur), "unmoved fold still never checkpoints");
                Ok(())
            })
            .unwrap();

        // 2. Contended read lock fails as UNKNOWN while the fold lock is held.
        let held = tasks.folds.record.lock().unwrap();
        let err = tasks.with_record(|_| Ok(())).expect_err("contended lock must return UNKNOWN");
        drop(held);
        assert!(err.contains("UNKNOWN") && err.contains("read lock wait"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_write_lands_behind_a_held_record_lock_and_a_read_names_the_holder() {
        let dir = std::env::temp_dir().join(format!("fleetd-tasks-lock-holder-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let row = serde_json::json!({
            "id": "task/1", "kind": "task", "state": "open",
            "at": 1_700_000_000.0, "created": 1_700_000_000.0, "ev": "add", "by": "tester", "title": "hello"
        });
        std::fs::write(dir.join("follow.jsonl"), format!("{row}\n")).unwrap();
        // The read owes 1 s and the write owes 15 s. The hold is released by a signal, not by a clock, so the
        // test proves the WAIT each owes without waiting on wall time of its own.

        let tasks = std::sync::Arc::new(crate::Tasks::open(&dir));
        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = {
            let tasks = std::sync::Arc::clone(&tasks);
            std::thread::spawn(move || {
                tasks.with_record_write("tester", move |record| {
                    record.refresh()?;
                    // Said from inside the lock: the hold is taken and NAMED by the time this arrives.
                    let _ = held_tx.send(());
                    // Held until the caller says so, so the hold outlasts the read's whole wait.
                    let _ = release_rx.recv();
                    Ok(())
                })
            })
        };
        held_rx.recv().expect("the holder took the record's lock");

        let err = tasks.with_record(|_| Ok(())).expect_err("a read behind the hold answers UNKNOWN");
        assert!(err.contains("UNKNOWN") && err.contains("read lock wait"), "{err}");
        assert!(err.contains("tester"), "the refusal must name the holder: {err}");
        assert!(err.contains("has held it since"), "the refusal must say since when: {err}");

        // The write is issued WHILE the hold is still on, then the hold is released: it must wait past the read's
        // whole 200 ms and land once, never twice and never as an UNKNOWN.
        let landed = {
            let tasks = std::sync::Arc::clone(&tasks);
            std::thread::spawn(move || {
                let mut landed = 0;
                tasks
                    .with_record_write("writer", |record| {
                        record.refresh()?;
                        landed += 1;
                        Ok(())
                    })
                    .expect("a write behind the hold lands");
                landed
            })
        };
        release_tx.send(()).expect("the holder is told to let go");
        assert_eq!(landed.join().expect("the write answered"), 1, "the write landed once, never twice");
        holder.join().expect("the holder's write answered").expect("the holder's write landed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The hold is long enough because of the code under test, not because of a clock: each read spends its whole
    /// `follow.read_lock_wait_ms` waiting, and the holder is let go only once two of them have given up. The write's
    /// own bound is what decides: on the read's key it gives up before the hold ends, on the write's key it lands.
    #[test]
    fn a_resident_comment_written_behind_a_held_record_lock_lands_once() {
        let dir = std::env::temp_dir().join(format!("fleetd-tasks-lock-resident-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let row = serde_json::json!({
            "id": "task/1", "kind": "task", "state": "open", "rev": 4,
            "at": 1_700_000_000.0, "created": 1_700_000_000.0, "ev": "add", "by": "tester", "title": "hello"
        });
        std::fs::write(dir.join("follow.jsonl"), format!("{row}\n")).unwrap();
        // Each read owes 1 s, so two of them hold for about 2 s: longer than a write bounded by the read's bound,
        // far shorter than one bounded by the write's (15 s).

        let tasks = std::sync::Arc::new(crate::Tasks::open(&dir));
        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = {
            let tasks = std::sync::Arc::clone(&tasks);
            std::thread::spawn(move || {
                tasks.with_record_write("tester", move |record| {
                    record.refresh()?;
                    // Said from inside the lock: the hold is taken and NAMED by the time this arrives.
                    let _ = held_tx.send(());
                    // Held until the test says the reads have given up, so the hold outlasts each of their waits.
                    let _ = release_rx.recv();
                    Ok(())
                })
            })
        };
        held_rx.recv().expect("the holder took the record's lock");

        // The write is issued first, so it is waiting while the reads wait beside it.
        let written = {
            let tasks = std::sync::Arc::clone(&tasks);
            std::thread::spawn(move || tasks.end_block("task/1", 4, "UNBLOCKED: what it waits for has ended", 6.0))
        };

        // Each read answers UNKNOWN and NAMES the hold it waited past: the criterion's "each of the other calls
        // either writes or names the call that works".
        for _ in 0..2 {
            let read = tasks
                .with_record(|_| Ok(()))
                .expect_err("a read behind the hold answers UNKNOWN");
            assert!(read.contains("UNKNOWN") && read.contains("tester"), "the read names the holder: {read}");
            assert!(read.contains("read lock wait"), "a read names the read's wait: {read}");
            assert!(read.contains("has held it since"), "the read says since when: {read}");
        }
        release_tx.send(()).expect("the holder is told to let go");
        holder.join().expect("the holder's write answered").expect("the holder's write landed");

        // The resident's comment lands, once and never twice.
        assert!(
            written.join().expect("end_block answered")
                .expect("the resident's comment lands behind a held record lock")
        );
        let row = tasks.row("task/1").expect("the row reads").expect("the row is there");
        let comments = row.get("comments").and_then(serde_json::Value::as_array).cloned().unwrap_or_default();
        assert_eq!(comments.len(), 1, "the comment landed once and never twice: {comments:?}");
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

        let mut rec = Record::open(&dir, bounded(&dir, 4, 1048576)).unwrap();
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
