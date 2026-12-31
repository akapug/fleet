//! Typed domain records for `fleetd-chat`.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Ed25519 row signature envelope (`ksig` field in JSONL rows).
/// `at` is the server commit timestamp in nanoseconds, stamped under the room lock
/// AFTER signing and omitted from `canonical_row_bytes`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ksig {
    pub v: u32, pub pk: String, pub sig: String,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub at: Option<u64>,
    /// Shared-room decision metadata (`ksig.rc`). The signature covers the words and the sender,
    /// not the running number and the rule, which are the home's word.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub rc: Option<serde_json::Value>,
    #[serde(default, flatten)] pub extra: BTreeMap<String, serde_json::Value>,
}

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

    /// Durability only, never authority. These are producer fields, not a
    /// search of text, quoted replies, a helper's label, or operation keys.
    /// Dispatch kinds are build/review, not risk labels. Untagged agent orders batch too.
    pub(crate) fn immediate_ack(&self, settings: &crate::settings::Settings) -> bool {
        let origin = self.origin.as_deref().unwrap_or_default();
        crate::needs_act::owner_message_origin(origin)
            || origin == "voice-front"
            || self.foreign.as_ref().is_some_and(|source| !source.is_null())
            || self.extra.contains_key("relay_owner")
            || self.extra.contains_key(crate::ownerproof::FIELD)
            || self.from.eq_ignore_ascii_case(crate::owner_cards::OWNER)
            || crate::needs_act::owner_names(settings).contains(&self.from.to_lowercase())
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
    #[serde(default)] pub tail: Option<String>,
    #[serde(default, flatten)] pub extra: BTreeMap<String, serde_json::Value>,
}

/// Summary returned by `log_flush`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlushReport {
    pub journal_file: String, pub rooms_flushed: usize, pub rows_flushed: usize, pub rotation_gaps: usize,
    /// Why this flush wrote nothing (`rotate_flush::write_refusal`: a scratch bus over the live journal).
    #[serde(default, skip_serializing_if = "Option::is_none")] pub isolated: Option<String>,
    #[serde(default)] pub rooms_ok: usize,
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
    /// Torn or undecodable lines from the cut prefix set aside whole in `torn_path`.
    #[serde(default)] pub torn_quarantined: usize,
    /// Sidecar file beside the room where quarantined torn lines were appended whole.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub torn_path: Option<String>,
}
