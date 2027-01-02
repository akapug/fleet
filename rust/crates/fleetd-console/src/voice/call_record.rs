//! What stands on the sheet of one call, and the files the sheets are kept in.

use super::heard::CallKey;
use super::text::normalize_sentence;
use fleetd_infra::fs::{create_private_dirs, read_no_follow, replace_atomic, ReplaceOptions};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Maximum file size accepted when reloading a persisted call sheet.
const MAX_CALL_FILE_BYTES: u64 = 512 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HeardState {
    Pending,
    Heard,
    Unheard,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ItemState {
    Out,
    Back,
    Told,
    Failed,
    Changed,
}

/// Which way his words came in. It goes with them to every row they become: what he said on the phone is never his typed word.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TurnSource {
    #[default]
    Page,
    Phone,
}

impl TurnSource {
    /// Not written on a sheet: a sheet of the page, and one from before there was a phone, says nothing.
    fn is_page(&self) -> bool {
        *self == Self::Page
    }

    /// The origin of a row that carries his words from here.
    pub(crate) fn origin(self) -> &'static str {
        match self {
            Self::Page => "web",
            Self::Phone => fleetd_chat::needs_act::PHONE_ORIGIN,
        }
    }

    /// The origin of a row the voice writes in its own name about words from here: of a call it is on none of his rails.
    pub(crate) fn seat_origin(self) -> &'static str {
        match self {
            Self::Page => "web",
            Self::Phone => "voice-front",
        }
    }

    /// How the voice's own rows quote him.
    pub(crate) fn he_said(self) -> &'static str {
        match self {
            Self::Page => "He said on his signed-in page",
            Self::Phone => "He said by phone",
        }
    }
}

/// The page's exact playback boundary. Times describe the last piece, never how many words to count.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct CutReceipt {
    pub heard: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub played_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub piece_ms: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct CallTurn {
    pub role: String,
    pub row_id: String,
    pub turn_id: String,
    pub text: String,
    pub at_ms: u64,
    pub heard: HeardState,
    /// A cut is still incomplete. None: no receipt. Empty prefix: nothing sounded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cut: Option<CutReceipt>,
    /// Unheard because he hung up before it was played to the end, and called again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hung_up: bool,
    /// Which way these words of his came in.
    #[serde(default, skip_serializing_if = "TurnSource::is_page")]
    pub via: TurnSource,
    /// The turn of his that this answer came back for. `turn_id` stays empty then: by it a cut into the opening line would
    /// take this row too, and "that" would mean both.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub answers: String,
    /// She ran a command for these words of his.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub looked: bool,
}

impl CallTurn {
    /// Leave pending rows as before, but never count the unsounded tail of an interrupted row.
    pub(crate) fn spoken(&self) -> Option<&str> {
        if self.role != "assistant" {
            return None;
        }
        if self.heard == HeardState::Unheard {
            let prefix = &self.cut.as_ref()?.heard;
            return (!prefix.is_empty()).then_some(prefix);
        }
        Some(&self.text)
    }

    /// Words he said to others while the line was open: of them the sheet keeps the time and the row, and no text.
    pub(crate) fn not_to_her(&self) -> bool {
        self.role == "user" && self.text.is_empty()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct CallItem {
    pub num: usize,
    pub about: String,
    pub what: String,
    pub when_ms: u64,
    pub state: ItemState,
    pub result: Option<String>,
    pub source: String,
    pub turn_id: String,
    pub row_id: Option<String>,
}

/// A question that was out when the console stopped.
pub(crate) struct OpenQuestion {
    pub item: usize,
    /// The original addressee, even when a different line is open at restart.
    pub line_seat: Option<String>,
    pub row_id: String,
    pub about: String,
    /// The Call window it was asked with.
    pub window: Option<String>,
    /// The browser call it was asked in, by the page's own name; empty when it came typed or by phone.
    pub call: String,
}

impl OpenQuestion {
    pub(super) fn asked_in(&self) -> CallKey {
        CallKey::new(self.window.as_deref(), &self.call)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SentOrder {
    pub norm: String,
    pub when_ms: u64,
    /// Its row in the room; none while it is still being posted.
    #[serde(default)]
    pub row_id: Option<String>,
}

/// What two orders are compared by: the agent and his words. By phone the same words are another order: neither stands for the other.
pub(crate) fn order_key(seat: &str, words: &str, via: TurnSource) -> String {
    format!("{seat}|{}{}", if via == TurnSource::Phone { "phone|" } else { "" }, normalize_sentence(words))
}

/// The agent he is on a straight line with: until he comes back, his words go to it and to nobody else.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Line {
    pub seat: String,
    /// The name he hears for it.
    pub label: String,
    /// Which way he asked for it, and the Call window he asked with: words that come another way are not meant for it.
    pub via: TurnSource,
    pub window: Option<String>,
    /// When a call began that is with it from the start; 0: he asked for it in the call.
    #[serde(default)]
    pub since_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct CallRecord {
    pub v: u8,
    pub id: String,
    pub started_ms: u64,
    pub updated_ms: u64,
    pub ended: bool,
    pub next_item: usize,
    pub turns: Vec<CallTurn>,
    pub items: Vec<CallItem>,
    #[serde(default)]
    pub quiet_turns: Vec<String>,
    #[serde(default)]
    pub recent_orders: Vec<SentOrder>,
    /// His words that came by a phone call: the row of each, and the Call window it came with. Without that window nothing more
    /// is posted for them, also not by the server after this one.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub by_call: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub names: std::collections::BTreeMap<String, String>,
    /// The latest browser call name known per window on this sheet ("" is the page's own window, a Call window its id): the last name that opened or came with words.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub latest_calls: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<Line>,
}

impl CallRecord {
    pub(super) fn new(now_ms: u64) -> Self {
        Self {
            v: 1,
            id: format!("{now_ms:013}"),
            started_ms: now_ms,
            updated_ms: now_ms,
            ended: false,
            next_item: 1,
            turns: Vec::new(),
            items: Vec::new(),
            quiet_turns: Vec::new(),
            recent_orders: Vec::new(),
            by_call: Default::default(),
            names: Default::default(),
            latest_calls: Default::default(),
            line: None,
        }
    }
}

/// One row his door signed: the voice page played it to its end (`heard`) or his chat page of that agent's lane had it open
/// and visible (`seen`). Its id and the time, once each, for `fleetd_chat::ownerread::Told`.
pub(crate) fn note_sign(global_dir: &Path, row_id: &str, how: &str) -> Result<(), String> {
    if !fleetd_chat::render::is_row_id(row_id) { return Ok(()); }
    let path = fleetd_chat::ownerread::heard_path(global_dir);
    // Once per row: a row his door already signed is not signed again by the other door, nor by the same one twice.
    if fleetd_chat::ownerread::heard_marks(global_dir).0.iter().any(|(row, _, _)| row == row_id) { return Ok(()); }
    path.parent().map_or(Ok(()), |dir| create_private_dirs(dir).map_err(|e| e.to_string()))?;
    crate::owner_writes::append_jsonl_raw(&path, &serde_json::json!({"row": row_id, "at_ms": now_epoch_ms(), "how": how}))
}

pub(crate) fn open_signs(global_dir: &Path) -> Result<(), String> {
    let path = fleetd_chat::ownerread::heard_path(global_dir);
    if fleetd_chat::ownerread::heard_marks(global_dir).1.is_some() { return Ok(()); }
    path.parent().map_or(Ok(()), |dir| create_private_dirs(dir).map_err(|e| e.to_string()))?;
    crate::owner_writes::append_jsonl_raw(&path, &serde_json::json!({fleetd_chat::ownerread::SINCE_KEY: now_epoch_ms()}))
}

pub(crate) fn note_lane_call(state_root: &Path, seat: &str, event: &str) -> Result<(), String> {
    let (dir, now) = (state_root.join("voice-calls"), now_epoch_ms());
    let kept = sheets(&dir, true);
    let mut sheet: serde_json::Value = match kept.first().filter(|_| event != "open") {
        Some(path) => serde_json::from_slice(&fleetd_infra::fs::read_regular(path).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?,
        None if event == "open" => serde_json::json!({"v": 1, "id": format!("{now:013}-dm"), "seat": seat, "started_ms": now, "ended": false, "turns": 0}),
        None => return Ok(()),
    };
    if sheet["ended"] != false || sheet["seat"] != seat { return Ok(()); }
    sheet["updated_ms"] = now.into();
    sheet["ended"] = (event == "close").into();
    sheet["turns"] = (sheet["turns"].as_u64().unwrap_or(0) + u64::from(event == "turn")).into();
    create_private_dirs(&dir).map_err(|e| e.to_string())?;
    if event == "open" { kept.iter().for_each(|old| { let _ = std::fs::remove_file(old); }); }
    replace_atomic(&dir.join(format!("{}.json", sheet["id"].as_str().unwrap_or_default())), sheet.to_string().as_bytes(), ReplaceOptions { mode: 0o600 }).map_err(|e| e.to_string())
}

/// The front's own sheets; a call in an agent's lane is none of its calls.
pub(super) fn list_call_files(dir: &Path) -> Vec<PathBuf> { sheets(dir, false) }

fn sheets(dir: &Path, lane: bool) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "json") && p.to_string_lossy().ends_with("-dm.json") == lane)
        .collect();
    // Filenames are zero-padded epoch ms (`<start>.json`), so reverse lexicographic is newest first.
    paths.sort();
    paths.reverse();
    paths
}

pub(super) fn read_call_file(path: &Path) -> Option<CallRecord> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() > MAX_CALL_FILE_BYTES {
        return None;
    }
    let (bytes, truncated) = read_no_follow(path, MAX_CALL_FILE_BYTES, false).ok()?;
    if truncated {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

/// Clears all but the newest `keep`. One with a folder `<id>.review` beside it is kept for the tests, however old.
pub(super) fn prune_old_call_files(dir: &Path, keep: usize) {
    for old in list_call_files(dir).into_iter().skip(keep).filter(|old| !old.with_extension("review").is_dir()) {
        let id = old.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        // The sheet and its markers.
        for path in std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()) {
            if path.file_name().is_some_and(|name| name.to_string_lossy().starts_with(&id)) {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

pub(crate) fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}
