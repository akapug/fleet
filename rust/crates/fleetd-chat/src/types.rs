//! Typed domain records for `fleetd-chat` and the trait-abstracted `SearchIndex`.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Ed25519 row signature envelope (`ksig` field in JSONL rows).
/// `at` is the server commit timestamp in nanoseconds, stamped under the room lock
/// AFTER signing and omitted from `canonical_row_bytes`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ksig {
    pub v: u32, pub pk: String, pub sig: String,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub at: Option<u64>,
    #[serde(default, flatten)] pub extra: BTreeMap<String, serde_json::Value>,
}

/// Signature verification verdict for a chat row on the read path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SigVerdict {
    #[serde(rename = "VERIFIED")] Verified,
    #[serde(rename = "UNSIGNED")] Unsigned,
    #[serde(rename = "BAD-SIG")] BadSig,
}

impl SigVerdict {
    /// Human-readable display badge so callers never silently accept a tampered row.
    pub(crate) fn badge(self) -> &'static str {
        match self { Self::Verified => "[VERIFIED]", Self::Unsigned => "[UNSIGNED]", Self::BadSig => "[BAD-SIG]" }
    }
}

/// A tombstone's `redacted` field, as gen3's redact writes it (fleetd/chatread/redactrow.py _tombstone): who, when, why.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Redaction {
    pub by: String, pub at: String, pub because: String,
    #[serde(default, flatten)] pub extra: BTreeMap<String, serde_json::Value>,
}

/// Canonical chat bus JSONL row. Extra/unknown fields are preserved in `extra` so
/// signed rows round-trip without losing canonical bytes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ChatRow {
    pub ts: String, pub from: String,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub to: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub reply_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub rts: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub rfrom: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub rtext: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub react: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub un: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub tts: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub tfrom: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub vlane: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub vtip: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub vrid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub vref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub chain: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub payload: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub foreign: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub event: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub idem_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub redacted: Option<Redaction>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub redacted_quote: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub ksig: Option<Ksig>,
    #[serde(flatten)] pub extra: BTreeMap<String, serde_json::Value>,
}

fn non_empty(s: Option<&str>) -> bool { s.is_some_and(|s| !s.is_empty()) }

impl ChatRow {
    pub fn new(ts: impl Into<String>, from: impl Into<String>, text: impl Into<String>) -> Self {
        Self { ts: ts.into(), from: from.into(), text: Some(text.into()), ..Self::default() }
    }
    pub fn is_reply(&self) -> bool {
        !non_empty(self.react.as_deref()) && (non_empty(self.reply_to.as_deref()) || non_empty(self.rts.as_deref()))
    }
    pub fn is_verdict(&self) -> bool { non_empty(self.vtip.as_deref()) && non_empty(self.vrid.as_deref()) }
    pub fn has_signed_material(&self) -> bool {
        self.ksig.is_some() || self.chain.is_some()
            || ["turn", "receipt"].iter().any(|k| self.extra.get(*k).is_some_and(|v| !v.is_null()))
    }
}

/// Signature verification verdict for a single row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyRowResult {
    pub n: usize, pub from: String, pub state: String, pub payload: String,
    pub stored: Option<String>, pub reply_to: Option<String>, pub ksig: String, pub ksig_detail: Option<String>,
}

/// Aggregate room verification result (`exit_code` is 0 clean, 1 finding, 3 unknown).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifySummary {
    pub room: String, pub rows: usize, pub verified: usize, pub unsigned: usize, pub bad_sig: usize, pub mismatch: usize,
    /// The payload tally gen3's verify prints beside MISMATCH (fleetd/chatread/signing.py verify_answer).
    #[serde(default)] pub ok: usize,
    #[serde(default)] pub legacy: usize,
    #[serde(default)] pub chain_unsigned: usize,
    pub fault: Option<String>, pub exit_code: i32, pub findings: Vec<VerifyRowResult>,
}

/// Summary of one chat room or DM lane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomSummary {
    pub room: String, pub is_dm: bool, pub rows: usize, pub last_ts: Option<String>, pub last_from: Option<String>,
}

/// Ack disposition for an addressed message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AckState { Done, Blocked }

/// Checked evidence attached to a `done` ack on an `[ACT]` ask.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AckEvidence {
    #[serde(default, skip_serializing_if = "Option::is_none")] pub reply: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub task: Option<String>,
}

impl AckEvidence {
    pub fn is_empty(&self) -> bool { self.reply.is_none() && self.sha.is_none() && self.task.is_none() }
}

/// Persistent ack state record written to `state/ack/<slug>.jsonl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AckRecord {
    pub ts: String, pub seat: String, pub row: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")] pub rows: Vec<String>,
    pub state: AckState,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub evidence: Option<AckEvidence>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")] pub break_glass: bool,
    #[serde(default, flatten)] pub extra: BTreeMap<String, serde_json::Value>,
}

impl AckRecord {
    pub(crate) fn all_rows(&self) -> Vec<&str> {
        if self.rows.is_empty() { vec![self.row.as_str()] } else { self.rows.iter().map(String::as_str).collect() }
    }
}

/// Classification of a pending obligation item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING-KEBAB-CASE")]
pub enum PendingKind { Owed, DoneUnchecked, Blocked }

/// One owed obligation in `pending`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingItem {
    pub room: String, pub row_id: String, pub ts: String, pub from: String, pub addressee: String,
    pub is_act: bool, pub kind: PendingKind, pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub evidence: Option<AckEvidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub note: Option<String>,
}

/// Seat roster membership entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RosterEntry {
    pub seat: String, pub rooms: Vec<String>, pub aliases: Vec<String>, pub joined_at: String, pub updated_at: String,
    #[serde(default)] pub disowned: bool,
    #[serde(default, flatten)] pub extra: BTreeMap<String, serde_json::Value>,
}

/// Signed/recorded seat rename contract (`native-identity-rename/1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SeatRenameRecord {
    pub schema: String, pub old_seat: String, pub new_seat: String, pub ts: String,
    pub dm_redirect_from: String, pub dm_redirect_to: String,
    #[serde(default, flatten)] pub extra: BTreeMap<String, serde_json::Value>,
}

/// High-water flush mark per room in `.chat-flush.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FlushMark {
    pub n: usize,
    /// The last journaled row's fingerprint; gen3 writes null for a room it marked empty (or a DM lane it re-based), and
    /// the marks file is shared with it.
    #[serde(default)] pub tail: Option<String>,
    #[serde(default, flatten)] pub extra: BTreeMap<String, serde_json::Value>,
}

/// Summary returned by `log_flush`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlushReport {
    pub journal_file: String, pub rooms_flushed: usize, pub rows_flushed: usize, pub rotation_gaps: usize,
    /// Why this flush wrote nothing (`rotate_flush::write_refusal`: a scratch bus over the live journal).
    #[serde(default, skip_serializing_if = "Option::is_none")] pub isolated: Option<String>,
    /// Rooms read and checked without error (gen3 `flushed_rooms`), including healthy rooms with no new rows.
    #[serde(default)] pub rooms_ok: usize,
    /// Rooms that refused to read or validate during this pass (`room -> reason`), matching gen3 `quarantined`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")] pub quarantined: BTreeMap<String, String>,
    /// Valid rows past the previous flush mark in quarantined rooms, still stranded in RAM.
    #[serde(default)] pub stranded_rows: usize,
}

/// Summary returned by `restore_journal`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreReport {
    pub files_read: usize,
    /// Journal days not read: none of their rows can sit inside `chat.room_window_s`.
    #[serde(default)] pub files_skipped_window: usize,
    pub rooms_restored: usize, pub rows_restored: usize,
    /// Rows the rooms already held, kept byte for byte below each restore marker.
    #[serde(default)] pub live_rows_kept: usize,
    /// Rooms already holding this boot's marker, or every journal row already.
    #[serde(default)] pub rooms_skipped: usize,
    /// Rooms whose lock was refused: nothing written there, and the boot latch retries.
    #[serde(default)] pub rooms_lock_refused: Vec<String>,
    /// DM lane records: a DM lane is never put back on the bus.
    #[serde(default)] pub dm_records_skipped: usize,
    #[serde(default)] pub rows_outside_window: usize,
    /// Records journaled more than once (a rotation gap re-logs its room), restored once.
    #[serde(default)] pub repeated_records: usize,
    pub torn_records: usize, pub orphan_lines: usize,
    /// Why the restore merged no flush marks (`rotate_flush::write_refusal`).
    #[serde(default, skip_serializing_if = "Option::is_none")] pub isolated: Option<String>,
    pub sentinel_written: bool,
    /// Cursors that named another file than the room's (a reboot took it), put after their row on the restored file.
    #[serde(default)] pub cursors_reanchored: usize,
    /// Such cursors that stood at the room's start, at its start.
    #[serde(default)] pub cursors_at_start: usize,
    /// Cursors on the live file the restore rewrote, moved down by the rows it put above.
    #[serde(default)] pub cursors_shifted: usize,
    /// Such cursors whose row did not come back: at the room's start, so every row is delivered again, none skipped.
    #[serde(default)] pub cursors_rewound: usize,
    /// Wake cursors whose row did not come back: after this boot's restore marker, so the restored rows ring no one.
    #[serde(default)] pub cursors_wake_at_marker: usize,
    /// Cursor files of a restored room that would not read or parse: left as they were, so each is a seat the restore
    /// could not place. Counted whole; the first few named in `cursors_unreadable_paths`.
    #[serde(default)] pub cursors_unreadable: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")] pub cursors_unreadable_paths: Vec<String>,
}

/// Summary returned by `window_retention`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionReport {
    pub room: String, pub original_rows: usize, pub dropped_rows: usize,
    pub kept_rows: usize, pub cursors_remapped: usize, pub acks_pruned: usize,
}

/// One search hit returned by `SearchIndex`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    pub room: String, pub row_index: usize, pub row_id: Option<String>,
    pub ts: String, pub from: String, pub text: String,
}

/// Trait-abstracted search index so SQLite FTS5 trigram indexing (`rusqlite`) can
/// drop in without changing callers once vendored.
pub trait SearchIndex {
    fn index_row(&mut self, room: &str, row_index: usize, row: &ChatRow);
    fn remove_room(&mut self, room: &str);
    fn search(&self, query: &str, room_filter: Option<&str>, limit: usize) -> Vec<SearchHit>;
}

/// Pure-Rust trigram + substring search index (zero external DB dependency).
#[derive(Debug, Default, Clone)]
pub struct InMemorySearchIndex { docs: Vec<SearchHit> }

impl InMemorySearchIndex {
    pub fn new() -> Self { Self::default() }
}

impl SearchIndex for InMemorySearchIndex {
    fn index_row(&mut self, room: &str, row_index: usize, row: &ChatRow) {
        self.docs.push(SearchHit {
            room: room.to_string(), row_index, row_id: row.id.clone(),
            ts: row.ts.clone(), from: row.from.clone(), text: row.text.clone().unwrap_or_default(),
        });
    }
    fn remove_room(&mut self, room: &str) { self.docs.retain(|h| h.room != room); }
    fn search(&self, query: &str, room_filter: Option<&str>, limit: usize) -> Vec<SearchHit> {
        let q = query.trim().to_lowercase();
        if q.is_empty() || limit == 0 { return Vec::new(); }
        self.docs.iter().rev()
            .filter(|h| room_filter.is_none_or(|r| h.room == r)
                && (h.text.to_lowercase().contains(&q) || h.from.to_lowercase().contains(&q)))
            .take(limit).cloned().collect()
    }
}
