//! Canonical paths, `.dm-redirect` resolution, `O_APPEND` torn-newline repair,
//! byte-exact `arc-chat-row/1\n` Ed25519 `ksig` signing/verification, keyring &
//! `machine-keys.json`, 72 `SUBSYSTEMS`, and `verify` (RC 0/1/3).

use fleetd_infra::filecache::FileStamp;
use crate::error::{ChatError, Result, RC_CLEAN, RC_FINDING, RC_UNKNOWN};
use crate::types::{ChatRow, Ksig, VerifyRowResult, VerifySummary};
use fleetd_infra::crypto;
pub use fleetd_infra::crypto::{blake2b, blake2b_hex};
use fleetd_infra::fs::LockGuard;
use fleetd_infra::time::UtcTimestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

pub const DM_PREFIX: &str = "dm-";
pub const STATE_SUBDIR: &str = "state";
pub const CURSOR_FAMILY: &str = "cursor";
pub const ACK_FAMILY: &str = "ack";
pub const REDACTED_FAMILY: &str = "redacted";
pub const LOCK_FAMILY: &str = "lock";
pub const ROSTER_FAMILY: &str = "roster";
pub const ROWHOME_FAMILY: &str = "rowhome";
pub const ROOM_SCAN_CAP: usize = 16;

pub const KSIG_DOMAIN: &[u8] = b"arc-chat-row/1\n";
pub const KSIG_VERSION: u32 = 1;
pub const STATE_VERIFIED: &str = "VERIFIED";
pub const STATE_UNSIGNED: &str = "UNSIGNED";
pub const STATE_BAD_SIG: &str = "BAD-SIG";

pub const CHAT_TAG: &str = "chat:b2b:";
pub const REPLY_TAG: &str = "chat:reply:b2b:";
pub const VERDICT_TAG: &str = "chat:verdict:b2b:";
pub const REACT_TAG: &str = "chat:react:b2b:";
pub const FIELD_SEP: &str = "\x1e";

pub const MACHINE_KEY_CURRENT: &str = "current";
pub const MACHINE_KEY_RETIRED: &str = "retired";
pub const MACHINE_KEY_REVOKED: &str = "revoked";

/// Signing class of a machine subsystem sender.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SenderClass {
    Verify,
    Status,
}

pub const SUBSYSTEMS: &[(&str, SenderClass)] = &[
    // VERIFY (10): a seat acts on these rows; never written unsigned.
    ("auto-land", SenderClass::Verify),
    ("auto-meld", SenderClass::Verify),
    ("actuator-review", SenderClass::Verify),
    ("queue-refill", SenderClass::Verify),
    ("recut", SenderClass::Verify),
    ("interrupts", SenderClass::Verify),
    ("override", SenderClass::Verify),
    ("dispatches", SenderClass::Verify),
    ("room-relay", SenderClass::Verify),
    ("ask-close", SenderClass::Verify),
    ("decisions", SenderClass::Status),
    ("autocompact", SenderClass::Status),
    ("autoswitch", SenderClass::Status),
    ("agentmint-bridge", SenderClass::Status),
    ("beacons", SenderClass::Status),
    ("calibrate", SenderClass::Status),
    ("capacity-roster", SenderClass::Status),
    ("chat-durability", SenderClass::Status),
    ("chat-signing", SenderClass::Status),
    ("ci", SenderClass::Status),
    ("checkout-watch", SenderClass::Status),
    ("costprobe", SenderClass::Status),
    ("tuning", SenderClass::Status),
    ("faucet-watch", SenderClass::Status),
    ("gate-canary", SenderClass::Status),
    ("goal-steps", SenderClass::Status),
    ("fab-alarm", SenderClass::Status),
    ("fleet-rearm", SenderClass::Status),
    ("idle-dispatch", SenderClass::Status),
    ("incident-watch", SenderClass::Status),
    ("idle-offer", SenderClass::Status),
    ("meetings", SenderClass::Status),
    ("bones", SenderClass::Status),
    ("land-meter", SenderClass::Status),
    ("error-idle", SenderClass::Status),
    ("autofold", SenderClass::Status),
    ("goal-rearm", SenderClass::Status),
    ("maintguard", SenderClass::Status),
    ("morning-report", SenderClass::Status),
    ("notify", SenderClass::Status),
    ("p0-autoroute", SenderClass::Status),
    ("owed-bot", SenderClass::Status),
    ("plan-prompt", SenderClass::Status),
    ("precompute", SenderClass::Status),
    ("preread", SenderClass::Status),
    ("pressure-watch", SenderClass::Status),
    ("prompt-stall", SenderClass::Status),
    ("proxy-fork-watch", SenderClass::Status),
    ("proxywatch", SenderClass::Status),
    ("remote-relay", SenderClass::Status),
    ("resume-turn", SenderClass::Status),
    ("resume-turn/recovery", SenderClass::Status),
    ("resume-turn/wake", SenderClass::Status),
    ("run-next", SenderClass::Status),
    ("rogue-watchdog", SenderClass::Status),
    ("sa-echo", SenderClass::Status),
    ("scratch-gc", SenderClass::Status),
    ("seat-events", SenderClass::Status),
    ("seat-hold", SenderClass::Status),
    ("seat-check", SenderClass::Status),
    ("seat-rehome", SenderClass::Status),
    ("seat-relaunch", SenderClass::Status),
    ("settings", SenderClass::Status),
    ("silent-drop", SenderClass::Status),
    ("stale-bot", SenderClass::Status),
    ("strand", SenderClass::Status),
    ("superfan", SenderClass::Status),
    ("teams", SenderClass::Status),
    ("train-blame", SenderClass::Status),
    ("unit-identity", SenderClass::Status),
    ("upstream-watch", SenderClass::Status),
    ("watchdog", SenderClass::Status),
    ("worktree-gc", SenderClass::Status),
];

pub fn sender_class(name: &str) -> Option<SenderClass> {
    let norm = name.trim().to_lowercase();
    SUBSYSTEMS
        .iter()
        .find(|(k, _)| *k == norm)
        .map(|(_, class)| *class)
}

pub fn is_machine(name: &str) -> bool {
    sender_class(name).is_some()
}

pub fn is_service_name(_settings: &crate::settings::Settings, name: &str) -> bool {
    const SERVICE_SENDERS: &[&str] = &["ask-close", "main-watch", "reaper", "voice-front"];
    let name = name.trim();
    is_machine(name) || SERVICE_SENDERS.iter().any(|s| s.eq_ignore_ascii_case(name))
}

pub fn is_verify_sender(name: &str) -> bool {
    sender_class(name) == Some(SenderClass::Verify)
}


// ---------------------------------------------------------------------------
// Time, slug, sanitization, and canonical JSON
// ---------------------------------------------------------------------------

/// Current UTC timestamp formatted as `YYYY-MM-DDTHH:MM:SSZ` via `fleetd_infra::time::UtcTimestamp`.
pub fn now_ts() -> String {
    UtcTimestamp::now()
        .map(UtcTimestamp::format_utc_seconds)
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_string())
}

pub fn format_unix_ts(secs: u64) -> String {
    i64::try_from(secs)
        .ok()
        .and_then(|s| UtcTimestamp::from_unix_parts(s, 0))
        .map(UtcTimestamp::format_utc_seconds)
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_string())
}

/// Today's UTC date `YYYY-MM-DD` for journal filenames `chat-<date>.log`.
pub fn today_utc_date() -> String {
    UtcTimestamp::now()
        .map(UtcTimestamp::format_utc_date)
        .unwrap_or_else(|| "1970-01-01".to_string())
}

static LAST_COMMIT_STAMP: AtomicU64 = AtomicU64::new(0);

pub fn commit_stamp() -> u64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let mut prev = LAST_COMMIT_STAMP.load(Ordering::Relaxed);
    loop {
        let next = now.max(prev.saturating_add(1));
        match LAST_COMMIT_STAMP.compare_exchange_weak(
            prev,
            next,
            Ordering::SeqCst,
            Ordering::Relaxed,
        ) {
            Ok(_) => return next,
            Err(actual) => prev = actual,
        }
    }
}

pub use fleetd_infra::text::slug;

pub fn seat_key(seat: &str) -> String {
    let hash = blake2b_hex(seat.to_lowercase().as_bytes(), 4);
    format!("{}-{hash}", slug(seat))
}

/// The front's default state-root folder beneath `<fleet home>/_global`.
pub const FRONT_STATE_DIR: &str = "fleetd-front";

/// Canonical DM room name `dm-<seat_key>`.
pub fn dm_room(to: &str) -> String {
    format!("{DM_PREFIX}{}", seat_key(to))
}

/// The agent's own lane behind `room`: itself, or for a lane it keeps with one person the lane without his key. Whose a lane
/// is among the agents is asked of this one; what stands in a person's lane never stands in the agent's own.
pub fn agent_lane(room: &str) -> &str { fleetd_infra::text::person_lane(room).map_or(room, |(agent, _)| agent) }

/// Whether `room` is the lane an agent keeps with one person who is not the owner.
pub fn is_person_lane(room: &str) -> bool { fleetd_infra::text::person_lane(room).is_some() }

/// Whether `room` is a private lane of `seat`: the one it has under this name, or one it keeps with a person.
pub fn is_lane_of(room: &str, seat: &str) -> bool { !seat.is_empty() && agent_lane(room) == dm_room(seat) }

/// Read `fleetd.chat_dir` under `global`, confined to relative normal path components (default `"chat"`).
/// An override that escapes the root (absolute path, `..`, or empty) reads as `"chat"`.
pub fn chat_dir_setting(global: &Path) -> String {
    let raw = crate::settings::Settings::new(global)
        .foreign("fleetd.chat_dir")
        .and_then(|v| v.as_str().map(str::to_owned));
    match raw {
        Some(s) => {
            let trimmed = s.trim();
            let p = Path::new(trimmed);
            if trimmed.is_empty()
                || p.is_absolute()
                || p.components().any(|c| !matches!(c, std::path::Component::Normal(_)))
            {
                "chat".to_owned()
            } else {
                trimmed.to_owned()
            }
        }
        None => "chat".to_owned(),
    }
}

/// The ONE canonical reader of the chat store's `(chat_dir, state_root)` for an estate rooted at `global`.
///
/// 1. When `bound` (`(chat_dir, state_root)`) is supplied by the composed front, it is authoritative.
/// 2. Otherwise, read `fleetd.chat_dir` under `global` (default `"chat"`). When `<global>/fleetd-front`
///    exists as a directory (the live routed estate and split-root harnesses), `state_root` is
///    `<global>/fleetd-front` and `chat_dir` is `<global>/fleetd-front/<rel>`.
/// 3. Otherwise (coincident single-root staging or unit tests with no `fleetd-front` subtree),
///    `state_root` is `global` and `chat_dir` is `<global>/<rel>`.
pub fn resolve_store_paths(global: &Path, bound: Option<(&Path, &Path)>) -> (PathBuf, PathBuf) {
    if let Some((chat_dir, state_root)) = bound {
        return (chat_dir.to_path_buf(), state_root.to_path_buf());
    }
    let rel = chat_dir_setting(global);
    let front = global.join(FRONT_STATE_DIR);
    if front.is_dir() {
        (front.join(rel), front)
    } else {
        (global.join(rel), global.to_path_buf())
    }
}

/// The ONE canonical `ChatStore` constructor for an estate rooted at `global` (with optional front-bound
/// `(chat_dir, state_root)`), always binding `settings_root` to `global`.
pub fn resolve_chat_store(global: &Path, bound: Option<(&Path, &Path)>) -> ChatStore {
    let (chat_dir, state_root) = resolve_store_paths(global, bound);
    ChatStore::new(chat_dir, state_root).with_settings_root(global)
}

pub fn address_dm_text(seat: &str, text: &str) -> String {
    let seat = seat.trim();
    if seat.is_empty() {
        return text.to_owned();
    }
    let trimmed = text.trim_start();
    if let Some(after_at) = trimmed.strip_prefix('@') {
        if after_at.len() >= seat.len()
            && after_at[..seat.len()].eq_ignore_ascii_case(seat)
            && after_at[seat.len()..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_ascii_alphanumeric() && !matches!(c, '.' | '_' | '-'))
        {
            return text.to_owned();
        }
    }
    format!("@{seat} {text}")
}

/// Sanitize control characters for display/diagnostics (`_dsan`).
pub use fleetd_infra::text::dsan;

/// Recursively sort all JSON object keys so serialization is byte-exact with Python's
/// `json.dumps(obj, sort_keys=True, separators=(",", ":"), ensure_ascii=False)`.
pub fn canonicalize_value(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut sorted: BTreeMap<String, Value> = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k.clone(), canonicalize_value(v));
            }
            let mut out = Map::new();
            for (k, v) in sorted {
                out.insert(k, v);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonicalize_value).collect()),
        other => other.clone(),
    }
}

/// Canonical compact UTF-8 JSON bytes with sorted keys (no trailing newline).
pub fn canonical_json_bytes(val: &Value) -> Result<Vec<u8>> {
    let canon = canonicalize_value(val);
    Ok(serde_json::to_vec(&canon)?)
}

struct CanonicalValue<'a>(&'a Value);

fn serialize_canonical_map<S: serde::Serializer>(
    map: &Map<String, Value>,
    skip_key: Option<&str>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    use serde::ser::SerializeMap;
    let skip_present = skip_key.is_some_and(|k| map.contains_key(k));
    let len = map.len() - usize::from(skip_present);
    let mut prev: Option<&str> = None;
    let mut is_sorted = true;
    for k in map.keys() {
        if prev.is_some_and(|p| p > k.as_str()) {
            is_sorted = false;
            break;
        }
        prev = Some(k.as_str());
    }
    let mut m = serializer.serialize_map(Some(len))?;
    if is_sorted {
        for (k, v) in map {
            if skip_key == Some(k.as_str()) {
                continue;
            }
            m.serialize_entry(k, &CanonicalValue(v))?;
        }
    } else {
        let mut entries: Vec<(&str, &Value)> = map
            .iter()
            .filter(|(k, _)| skip_key != Some(k.as_str()))
            .map(|(k, v)| (k.as_str(), v))
            .collect();
        entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
        for (k, v) in entries {
            m.serialize_entry(k, &CanonicalValue(v))?;
        }
    }
    m.end()
}

impl serde::Serialize for CanonicalValue<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        match self.0 {
            Value::Object(map) => serialize_canonical_map(map, None, serializer),
            Value::Array(items) => {
                use serde::ser::SerializeSeq;
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(&CanonicalValue(item))?;
                }
                seq.end()
            }
            other => other.serialize(serializer),
        }
    }
}

struct CanonicalRowWithoutKsig<'a>(&'a Map<String, Value>);

impl serde::Serialize for CanonicalRowWithoutKsig<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serialize_canonical_map(self.0, Some("ksig"), serializer)
    }
}

/// Write byte-exact `arc-chat-row/1\n` || canonical_json(row without `ksig`) into `out` without cloning `Value`.
fn canonical_row_bytes_into(row: &Value, out: &mut Vec<u8>) -> Result<()> {
    let obj = row
        .as_object()
        .ok_or_else(|| ChatError::InvalidInput("chat row must be a JSON object".into()))?;
    out.clear();
    out.extend_from_slice(KSIG_DOMAIN);
    serde_json::to_writer(&mut *out, &CanonicalRowWithoutKsig(obj))?;
    Ok(())
}

/// Byte-exact `arc-chat-row/1\n` || canonical_json(row without `ksig`).
pub fn canonical_row_bytes(row: &Value) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(256);
    canonical_row_bytes_into(row, &mut out)?;
    Ok(out)
}

/// Sign a `ChatRow` with an Ed25519 32-byte seed, setting `row.ksig`.
pub fn sign_row(row: &mut ChatRow, seed: &[u8; 32]) -> Result<()> {
    row.ksig = None;
    let val = serde_json::to_value(&*row)?;
    let msg = canonical_row_bytes(&val)?;
    let pk = crypto::ed25519_public_key(seed);
    let sig = crypto::ed25519_sign(seed, &msg);
    row.ksig = Some(Ksig {
        v: KSIG_VERSION,
        pk: crypto::hex_encode(&pk),
        sig: crypto::hex_encode(&sig),
        at: None,
        rc: None,
        extra: BTreeMap::new(),
    });
    Ok(())
}

fn reply_field(s: &str) -> String {
    s.replace('\\', "\\\\").replace(FIELD_SEP, "\\x1e")
}

fn b2b_nfc(s: &str) -> String {
    let normalized = fleetd_infra::text::normalize_nfc(s);
    blake2b_hex(normalized.as_bytes(), 32)
}

struct PayloadFields<'a> {
    from: &'a str,
    text: Option<&'a str>,
    reply_to: Option<&'a str>,
    rts: Option<&'a str>,
    rfrom: Option<&'a str>,
    rtext: Option<&'a str>,
    react: Option<&'a str>,
    un: Option<bool>,
    tts: Option<&'a str>,
    tfrom: Option<&'a str>,
    vlane: Option<&'a str>,
    vtip: Option<&'a str>,
    vrid: Option<&'a str>,
    vref: Option<&'a str>,
}

impl PayloadFields<'_> {
    fn non_empty(s: Option<&str>) -> bool {
        s.is_some_and(|s| !s.is_empty())
    }

    fn is_reply(&self) -> bool {
        !Self::non_empty(self.react) && (Self::non_empty(self.reply_to) || Self::non_empty(self.rts))
    }

    fn is_verdict(&self) -> bool {
        Self::non_empty(self.vtip) && Self::non_empty(self.vrid)
    }

    fn compute(&self) -> String {
        if let Some(react) = self.react.filter(|s| !s.is_empty()) {
            let verb = if self.un.unwrap_or(false) {
                "unreact"
            } else {
                "react"
            };
            let joined = [
                reply_field(verb),
                reply_field(self.tts.unwrap_or("")),
                reply_field(self.tfrom.unwrap_or("")),
                reply_field(react),
                reply_field(self.from),
            ]
            .join(FIELD_SEP);
            return format!("{REACT_TAG}{}", b2b_nfc(&joined));
        }
        let body = self.text.unwrap_or("");
        if self.is_verdict() {
            let joined = [
                reply_field(self.vlane.unwrap_or("")),
                reply_field(self.vtip.unwrap_or("")),
                reply_field(self.vrid.unwrap_or("")),
                reply_field(self.vref.unwrap_or("")),
                reply_field(body),
            ]
            .join(FIELD_SEP);
            return format!("{VERDICT_TAG}{}", b2b_nfc(&joined));
        }
        if self.is_reply() {
            let mut fields = vec![
                reply_field(self.reply_to.unwrap_or("")),
                reply_field(self.rts.unwrap_or("")),
                reply_field(self.rfrom.unwrap_or("")),
            ];
            if let Some(rt) = self.rtext {
                fields.push(reply_field(rt));
            }
            fields.push(reply_field(body));
            let joined = fields.join(FIELD_SEP);
            return format!("{REPLY_TAG}{}", b2b_nfc(&joined));
        }
        format!("{CHAT_TAG}{}", b2b_nfc(body))
    }
}

fn payload_fields_from_obj(obj: &Map<String, Value>) -> PayloadFields<'_> {
    let str_opt = |k: &str| obj.get(k).and_then(Value::as_str);
    PayloadFields {
        from: str_opt("from").unwrap_or(""),
        text: str_opt("text"),
        reply_to: str_opt("reply_to"),
        rts: str_opt("rts"),
        rfrom: str_opt("rfrom"),
        rtext: str_opt("rtext"),
        react: str_opt("react"),
        un: obj.get("un").and_then(Value::as_bool),
        tts: str_opt("tts"),
        tfrom: str_opt("tfrom"),
        vlane: str_opt("vlane"),
        vtip: str_opt("vtip"),
        vrid: str_opt("vrid"),
        vref: str_opt("vref"),
    }
}

/// Zero-allocation schema check matching `serde_json::from_str::<ChatRow>` for torn-row detection.
fn validate_chat_row_object(obj: &Map<String, Value>) -> bool {
    let mut has_ts = false;
    let mut has_from = false;
    for (k, v) in obj {
        match k.as_str() {
            "ts" => {
                if !v.is_string() {
                    return false;
                }
                has_ts = true;
            }
            "from" => {
                if !v.is_string() {
                    return false;
                }
                has_from = true;
            }
            "id" | "text" | "reply_to" | "rts" | "rfrom" | "rtext" | "react" | "tts" | "tfrom"
            | "vlane" | "vtip" | "vrid" | "vref" | "payload" | "origin" | "event" | "idem_key" => {
                if !v.is_null() && !v.is_string() {
                    return false;
                }
            }
            "to" => {
                if !v.is_null() && !v.as_array().is_some_and(|a| a.iter().all(Value::is_string)) {
                    return false;
                }
            }
            "un" | "redacted_quote" => {
                if !v.is_null() && !v.is_boolean() {
                    return false;
                }
            }
            "chain" => {
                if !v.is_null() && v.as_u64().is_none() {
                    return false;
                }
            }
            "redacted" => {
                if !v.is_null()
                    && !v.as_object().is_some_and(|r| {
                        r.get("by").is_some_and(Value::is_string)
                            && r.get("at").is_some_and(Value::is_string)
                            && r.get("because").is_some_and(Value::is_string)
                    })
                {
                    return false;
                }
            }
            "ksig"
                if !v.is_null()
                    && !v.as_object().is_some_and(|ks| {
                        ks.get("v")
                            .and_then(Value::as_u64)
                            .and_then(|n| u32::try_from(n).ok())
                            .is_some()
                            && ks.get("pk").is_some_and(Value::is_string)
                            && ks.get("sig").is_some_and(Value::is_string)
                            && ks.get("at").is_none_or(|a| a.is_null() || a.as_u64().is_some())
                    })
                => {
                    return false;
                }
            _ => {}
        }
    }
    has_ts && has_from
}

pub fn payload_for(row: &ChatRow) -> String {
    PayloadFields {
        from: row.from.as_str(),
        text: row.text.as_deref(),
        reply_to: row.reply_to.as_deref(),
        rts: row.rts.as_deref(),
        rfrom: row.rfrom.as_deref(),
        rtext: row.rtext.as_deref(),
        react: row.react.as_deref(),
        un: row.un,
        tts: row.tts.as_deref(),
        tfrom: row.tfrom.as_deref(),
        vlane: row.vlane.as_deref(),
        vtip: row.vtip.as_deref(),
        vrid: row.vrid.as_deref(),
        vref: row.vref.as_deref(),
    }
    .compute()
}

// ---------------------------------------------------------------------------
// Keyring & machine-keys.json
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyFileDoc {
    pub public_key_hex: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<f64>,
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// Exclusive OS file lock guard for a room (`<chat_dir>/state/lock/<slug>.lock`).
/// Backed by `fleetd_infra::fs::LockGuard` (O_NOFOLLOW, inode-checked, explicitly unlocked on drop).
#[derive(Debug)]
pub struct RoomLockGuard {
    _guard: LockGuard,
}

// ---------------------------------------------------------------------------
// ChatStore
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ChatStore {
    pub chat_dir: PathBuf,
    pub global_dir: PathBuf,
    settings_root: Option<PathBuf>,
    /// The harness session one call proved it is the seat's own run in ([`crate::delivery::OWN_CALL`]); None on every
    /// store a call did not bind.
    own_call: Option<String>,
    gate: Option<PostGate>,
    /// Only on StoreChat's single-card DM store. Once the chat door was
    /// reached, a failure must not be retried as a second, unkeyed DM.
    pub(crate) card_post: Option<std::sync::Arc<std::sync::OnceLock<()>>>,
    pub rotation_retry_bytes: u64,
    pub room_window_min_drop_bytes: u64,
    pub boundary_rotate_rooms: usize,
    pub session_fence_retry_s: f64,
    pub room_window_s: f64,
    pub dup_send_window_s: f64,
    pub room_size_cap_bytes: u64,
    pub scan_cap_bytes: usize,
    pub reach_max_age_s: i64,
}

/// Asked right before a row of a store that carries it is written; shut, nothing is. A call holds one ([`ChatStore::with_gate`]).
#[derive(Clone)]
pub struct PostGate(std::sync::Arc<dyn Fn() -> bool + Send + Sync>);

impl PostGate {
    pub fn new(open: impl Fn() -> bool + Send + Sync + 'static) -> Self { Self(std::sync::Arc::new(open)) }
    pub fn open(&self) -> bool { (self.0)() }
}

impl std::fmt::Debug for PostGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("PostGate") }
}

/// Told of a new row: its room and the row.
type Told = std::sync::Arc<dyn Fn(&str, &ChatRow) + Send + Sync>;
/// By chat folder, who rings in this process for a row there that did not come through the post door.
static RINGS: std::sync::Mutex<BTreeMap<PathBuf, Told>> = std::sync::Mutex::new(BTreeMap::new());

/// Tell `told` from now on of each row that a writer of this process puts in a room of `chat_dir` by itself, as the console does.
/// One place, whichever store such a writer holds ([`crate::ChatDuty::bind_written`]).
pub(crate) fn ring_for(chat_dir: &Path, told: impl Fn(&str, &ChatRow) + Send + Sync + 'static) {
    RINGS.lock().unwrap_or_else(|e| e.into_inner()).insert(chat_dir.to_path_buf(), std::sync::Arc::new(told));
}

/// Create `dir` (and any missing parents). When `dir` is a dangling symlink (e.g.
/// `<state_root>/chat -> /dev/shm/fleet-chat` after a tmpfs reboot), `fs::create_dir_all(dir)`
/// fails with `EEXIST` because the symlink entry itself exists; follow the symlink chain and
/// create the final target directory instead.
pub fn ensure_dir_following_dangling_link(dir: &Path) -> std::io::Result<()> {
    let mut cur = dir.to_path_buf();
    for _ in 0..32 {
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = fs::read_link(&cur)?;
                cur = if target.is_absolute() {
                    target
                } else {
                    cur.parent().unwrap_or(Path::new(".")).join(target)
                };
            }
            Ok(_) => break,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(e),
        }
    }
    fs::create_dir_all(&cur)
}

impl ChatStore {
    const DEFAULT_ROTATION_RETRY_BYTES: u64 = 65_536;
    const DEFAULT_ROOM_WINDOW_MIN_DROP_BYTES: u64 = 262_144;
    const DEFAULT_BOUNDARY_ROTATE_ROOMS: usize = 16;
    const DEFAULT_SESSION_FENCE_RETRY_S: f64 = 0.5;
    const DEFAULT_ROOM_WINDOW_S: f64 = 604_800.0;
    const DEFAULT_DUP_SEND_WINDOW_S: f64 = 30.0;
    /// A room keeps its week (`DEFAULT_ROOM_WINDOW_S`): the inbox, the page and `--id` read only the room, so this is
    /// the brake for a room that runs away, never the everyday length.
    pub const DEFAULT_ROOM_SIZE_CAP_BYTES: u64 = 64 << 20;
    /// The window sweep leaves a room below this alone.
    pub(crate) const ROOM_WINDOW_FLOOR_BYTES: u64 = 2 << 20;
    pub const DEFAULT_SCAN_CAP_BYTES: usize = 524_288;
    pub const DEFAULT_REACH_MAX_AGE_S: i64 = 259_200;
    pub const POSITIONS_KEEP_EVERY_S: i64 = 180;

    pub fn new(chat_dir: impl Into<PathBuf>, global_dir: impl Into<PathBuf>) -> Self {
        Self {
            chat_dir: chat_dir.into(),
            global_dir: global_dir.into(),
            settings_root: None,
            own_call: None,
            gate: None,
            card_post: None,
            rotation_retry_bytes: Self::DEFAULT_ROTATION_RETRY_BYTES,
            room_window_min_drop_bytes: Self::DEFAULT_ROOM_WINDOW_MIN_DROP_BYTES,
            boundary_rotate_rooms: Self::DEFAULT_BOUNDARY_ROTATE_ROOMS,
            session_fence_retry_s: Self::DEFAULT_SESSION_FENCE_RETRY_S,
            room_window_s: Self::DEFAULT_ROOM_WINDOW_S,
            dup_send_window_s: Self::DEFAULT_DUP_SEND_WINDOW_S,
            room_size_cap_bytes: Self::DEFAULT_ROOM_SIZE_CAP_BYTES,
            scan_cap_bytes: Self::DEFAULT_SCAN_CAP_BYTES,
            reach_max_age_s: Self::DEFAULT_REACH_MAX_AGE_S,
        }
    }

    /// Override the directory `settings.json` is read from when the front's state root (`global_dir`)
    /// sits beneath the estate's `_global` directory (`<global>/fleetd-front`).
    pub fn with_settings_root(mut self, settings_root: impl Into<PathBuf>) -> Self { self.settings_root = Some(settings_root.into()); self }

    /// This store as one call sees it, with the session that call proved it is the seat's own run in.
    pub fn with_own_call(mut self, session: Option<&str>) -> Self { self.own_call = session.filter(|s| !s.is_empty()).map(str::to_owned); self }

    /// This store as one phone call sees it: every row written through it, however late, asks `gate` first.
    pub fn with_gate(mut self, gate: Option<PostGate>) -> Self { self.gate = gate; self }

    pub fn gate(&self) -> Option<&PostGate> { self.gate.as_ref() }

    /// Refused when the call this store writes for no longer stands.
    pub(crate) fn may_write(&self) -> Result<()> {
        match &self.gate {
            Some(gate) if !gate.open() => Err(ChatError::Unauthorized("the call is over; nothing was written".into())),
            _ => Ok(()),
        }
    }

    /// The session this store's call is proved the seat's own run in ([`Self::with_own_call`]).
    pub fn own_call(&self) -> Option<&str> { self.own_call.as_deref() }

    /// The directory `settings.json` is read from (`settings_root` when bound, else `global_dir`).
    pub fn settings_root(&self) -> &Path { self.settings_root.as_deref().unwrap_or(&self.global_dir) }

    pub fn ensure_dirs(&self) -> Result<()> {
        ensure_dir_following_dangling_link(&self.chat_dir)?;
        fs::create_dir_all(self.chat_dir.join("dm"))?;
        fs::create_dir_all(self.chat_dir.join(STATE_SUBDIR))?;
        fs::create_dir_all(&self.global_dir)?;
        Ok(())
    }

    pub fn room_key_path(&self, key: &str) -> PathBuf {
        if let Some(rest) = key.strip_prefix(DM_PREFIX) {
            self.chat_dir.join("dm").join(format!("{rest}.jsonl"))
        } else {
            self.chat_dir.join(format!("{key}.jsonl"))
        }
    }

    pub fn room_path(&self, room: &str) -> PathBuf {
        self.room_key_path(&slug(room))
    }

    pub fn state_family_dir(&self, family: &str) -> PathBuf {
        self.chat_dir.join(STATE_SUBDIR).join(family)
    }

    pub fn state_path(&self, family: &str, name: &str) -> PathBuf {
        self.state_family_dir(family).join(name)
    }

    pub fn ack_path(&self, room: &str) -> PathBuf {
        self.state_path(ACK_FAMILY, &format!("{}.jsonl", slug(room)))
    }


    pub fn redaction_ledger_path(&self, room: &str) -> PathBuf {
        self.state_path(REDACTED_FAMILY, &format!("{}.jsonl", slug(room)))
    }

    pub fn lock_path(&self, room: &str) -> PathBuf {
        self.state_path(LOCK_FAMILY, &format!("{}.lock", slug(room)))
    }

    /// Acquire the exclusive OS room write lock (`<chat_dir>/state/lock/<slug>.lock`).
    /// Duty 9's settings under this store's settings root (crate::settings).
    pub fn settings(&self) -> crate::settings::Settings {
        crate::settings::Settings::new(self.settings_root())
    }

    pub fn room_lock(&self, room: &str) -> Result<RoomLockGuard> {
        let wait = fleetd_infra::time::safe_duration_secs(self.settings().number("chat.shared_lock_wait_s"));
        self.room_lock_until(room, Instant::now() + wait)
    }

    pub fn named_lock(&self, name: &str) -> Result<RoomLockGuard> {
        let path = self.state_path(LOCK_FAMILY, name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let settings = self.settings();
        let deadline =
            Instant::now() + fleetd_infra::time::safe_duration_secs(settings.number("chat.shared_lock_wait_s"));
        let poll = crate::settings::LOCK_POLL;
        Ok(RoomLockGuard {
            _guard: LockGuard::exclusive_until(&path, deadline, poll)?,
        })
    }

    /// Acquire the exclusive OS room write lock until `deadline`.
    pub fn room_lock_until(&self, room: &str, deadline: Instant) -> Result<RoomLockGuard> {
        let path = self.lock_path(room);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let poll = crate::settings::LOCK_POLL;
        let guard = LockGuard::exclusive_until(&path, deadline, poll)?;
        Ok(RoomLockGuard { _guard: guard })
    }

    pub fn restored_sentinel(&self) -> PathBuf {
        self.chat_dir.join(".restored-this-boot")
    }

    pub fn dm_redirect_path(&self, room: &str) -> PathBuf {
        self.chat_dir.join(format!(".dm-redirect.{}", slug(room)))
    }

    pub fn keys_dir(&self) -> PathBuf {
        self.global_dir.join("keys")
    }

    pub fn fleet_global(&self) -> &Path { self.settings_root() }

    pub fn journal_dir(&self) -> PathBuf {
        self.fleet_global().join("journal")
    }

    /// Write a `.dm-redirect.<old_room>` file pointing to `target_room` (both must be `dm-*`).
    pub fn write_dm_redirect(&self, old_room: &str, target_room: &str) -> Result<()> {
        let old_slug = slug(old_room);
        let new_slug = slug(target_room);
        if !old_slug.starts_with(DM_PREFIX) || !new_slug.starts_with(DM_PREFIX) {
            return Err(ChatError::InvalidInput(
                "DM redirect requires dm-* room names".into(),
            ));
        }
        if old_slug == new_slug {
            return Err(ChatError::InvalidInput(
                "DM redirect cannot point to itself".into(),
            ));
        }
        ensure_dir_following_dangling_link(&self.chat_dir)?;
        atomic_write(&self.dm_redirect_path(&old_slug), new_slug.as_bytes())
    }

    /// Remove `room`'s own `.dm-redirect`, so the room is terminal again; `Ok(false)` when it had none.
    pub fn remove_dm_redirect(&self, room: &str) -> Result<bool> {
        match fs::remove_file(self.dm_redirect_path(room)) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Read a single `.dm-redirect.<slug>` hop. Returns `Ok(None)` on proven absence.
    pub fn read_dm_redirect(&self, room: &str) -> Result<Option<String>> {
        // An agent that is renamed takes the lanes it keeps with people along, each to that person's own.
        if let Some((agent, key)) = fleetd_infra::text::person_lane(&slug(room)) {
            return Ok(self.read_dm_redirect(agent)?.map(|next| format!("{next}--{key}")));
        }
        let path = self.dm_redirect_path(room);
        let bytes = match fleetd_infra::fs::read_regular(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(ChatError::UnknownStorage(format!(
                    "DM redirect is unreadable: {e}"
                )))
            }
        };
        let raw = String::from_utf8(bytes)
            .map_err(|e| ChatError::UnknownStorage(format!("DM redirect is unreadable: {e}")))?
            .trim()
            .to_string();
        let target = slug(&raw);
        if raw.is_empty() || target != raw || !target.starts_with(DM_PREFIX) || target == slug(room)
        {
            return Err(ChatError::UnknownStorage(format!(
                "DM redirect for {room} is malformed: {raw:?}"
            )));
        }
        Ok(Some(target))
    }

    /// Hop-bounded `.dm-redirect` resolution (`ROOM_SCAN_CAP = 16`) with cycle detection.
    pub fn resolve_dm_target(&self, room: &str) -> Result<String> {
        Ok(self.dm_lanes(room)?.pop().unwrap_or_default())
    }

    /// The lane that the agent behind `room` has now, by the rename on record ([`crate::roster::seat_now`]); None while the name
    /// is its own. The notes beside the rooms are in memory and a restart takes them; the record is on disk.
    fn renamed_lane(&self, room: &str) -> Option<String> {
        if let Some((agent, key)) = fleetd_infra::text::person_lane(room) {
            return self.renamed_lane(agent).map(|now| format!("{now}--{key}"));
        }
        let (name, _) = room.strip_prefix(DM_PREFIX)?.rsplit_once('-')?;
        if dm_room(name) == room { return crate::roster::seat_now(self, name).map(|now| dm_room(&now)); }
        // A name with a sign that a file name does not keep is found by its lane.
        let names = fleetd_infra::seat_name::current_names(self.fleet_global());
        let old = names.keys().find(|old| dm_room(old) == room)?;
        crate::roster::seat_now(self, old).map(|now| dm_room(&now))
    }

    /// Every lane a DM to `room` may stand in, the one a new row goes to last: a rename leaves the old rows where they were.
    /// A lane's own note says where it leads; one without a note is asked of the rename record.
    pub fn dm_lanes(&self, room: &str) -> Result<Vec<String>> {
        let mut target = slug(room);
        let mut lanes = Vec::new();
        for _hop in 0..ROOM_SCAN_CAP {
            if !target.starts_with(DM_PREFIX) {
                lanes.push(crate::roomname::key(&self.settings(), &target));
                return Ok(lanes);
            }
            if lanes.contains(&target) {
                return Err(ChatError::RedirectLoop(target));
            }
            let noted = self.read_dm_redirect(&target)?;
            lanes.push(target);
            // While a rename is on its way the record may still name the lane that the note leads away from.
            let next = noted.or_else(|| self.renamed_lane(lanes.last()?).filter(|now| !lanes.contains(now)));
            match next {
                None => return Ok(lanes),
                Some(next) => target = next,
            }
        }
        Err(ChatError::RedirectDepth(target))
    }

    /// Refuse a new row whose stored line (`line`, its newline included) passes the room line bound every room reader holds a line to (`fleetd_infra::lines::LINE_MAX_BYTES`), before the room changes: both room writers (this store's append and postop's signed append) call it on the final encoded row, so the poster hears the refusal and no row is half accepted.
    pub fn check_row_line(line: &[u8]) -> std::result::Result<(), String> {
        let bound = fleetd_infra::lines::line_max();
        let stored = line.strip_suffix(b"\n").unwrap_or(line).len();
        if stored > bound {
            return Err(format!(
                "chat: this row is {stored} bytes as stored, past the room line bound of {bound} bytes (fleetd_infra::lines::LINE_MAX_BYTES); nothing was written, post a shorter row"
            ));
        }
        Ok(())
    }

    /// Append one JSONL row while caller already holds `room_lock(&resolved)`.
    /// Stamps `ksig.at` under the lock (after signing) and performs torn-newline repair.
    pub fn append_row_locked(
        &self,
        resolved: &str,
        row: &mut ChatRow,
        sync: bool,
    ) -> Result<PathBuf> {
        self.append_with_ack_locked(resolved, row, sync, row.immediate_ack(&self.settings()), &mut false)
    }

    /// Keep room sync (including existing keyed writes) independent of the
    /// journal class. `appended` distinguishes an uncertain ACK from a refusal
    /// before the write, for the typed-word record kept by commit_row.
    pub(crate) fn append_with_ack_locked(
        &self,
        resolved: &str,
        row: &mut ChatRow,
        sync: bool,
        immediate: bool,
        appended: &mut bool,
    ) -> Result<PathBuf> {
        self.may_write()?;
        if row.foreign.as_ref().is_some_and(|f| !f.is_null()) { fleetd_infra::outside::came(self.fleet_global())?; }
        let shown = if row.text.as_deref().is_some_and(|s| s.contains('@') || s.contains("task/")) || row.extra.contains_key("dm") || row.rfrom.is_some() {
            serde_json::to_value(&*row)?.as_object().and_then(|m| crate::delivery::shown_answers(self, resolved, m))
        } else { None };
        if let Some(ref mut ks) = row.ksig {
            ks.at = Some(commit_stamp());
            if let Some(ids) = &shown { ks.extra.insert("shown_answers".into(), ids.clone()); }
        } else if let Some(ids) = &shown {
            row.extra.insert("shown_answers".into(), ids.clone());
        }
        let mut line = serde_json::to_vec(row)?;
        line.push(b'\n');
        Self::check_row_line(&line).map_err(ChatError::InvalidInput)?;
        let path = self.room_path(resolved);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        let mut file = fleetd_infra::fs::open_no_follow(
            &path,
            OpenOptions::new().create(true).read(true).append(true),
            false,
        )?;
        if !file.metadata()?.is_file() {
            return Err(ChatError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "room path must be a regular file",
            )));
        }

        // Torn-newline repair: if the file is non-empty and does not end with `\n`, insert one.
        let len = file.metadata()?.len();
        if len > 0 {
            file.seek(SeekFrom::End(-1))?;
            let mut last = [0u8; 1];
            file.read_exact(&mut last)?;
            if last[0] != b'\n' {
                file.write_all(b"\n")?;
            }
        }
        file.write_all(&line)?;
        *appended = true;
        let ack = (|| -> Result<()> {
            file.flush()?;
            if sync || immediate { file.sync_data()?; }
            crate::rotate_flush::journal_posted(self, resolved, row, immediate)
        })();
        crate::delivery::retire_whole(self, &row.from, shown.as_ref());
        ack.map(|_| path)
    }

    /// Append one JSONL row using `O_APPEND` under the room lock with `ksig.at` stamp and torn-newline repair.
    pub fn append_row(&self, room: &str, row: &ChatRow) -> Result<PathBuf> {
        let resolved = self.resolve_dm_target(room)?;
        let mut owned = row.clone();
        let immediate = owned.immediate_ack(&self.settings());
        let mut appended = false;
        let ack = {
            let _lock = self.room_lock(&resolved)?;
            self.append_with_ack_locked(&resolved, &mut owned, false, immediate, &mut appended)
        };
        if appended { self.tell_written(&resolved, &owned); }
        ack
    }

    /// The new row `row` stands in `resolved`, its lock is free, and the post door will not ring for it.
    pub(crate) fn tell_written(&self, resolved: &str, row: &ChatRow) {
        let told = RINGS.lock().unwrap_or_else(|e| e.into_inner()).get(&self.chat_dir).cloned();
        if let Some(told) = told { told(resolved, row) }
    }

    /// Install a public key JSON file into `keys/<seat>.json` (or `keys/public/<seat>.json`).
    pub fn install_public_key(&self, seat: &str, pk_hex: &str, elsewhere: bool) -> Result<PathBuf> {
        let seat = seat.trim();
        let seat_ok = !seat.is_empty()
            && seat.len() <= 64
            && seat != "."
            && seat != ".."
            && !seat.contains("..")
            && seat
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
        if !seat_ok {
            return Err(ChatError::InvalidInput(
                "seat name must be 1-64 safe key filename characters".into(),
            ));
        }
        let pk_bytes = crypto::hex_decode_lower(&pk_hex.to_lowercase())
            .ok_or_else(|| ChatError::BadKey("public_key_hex is not valid hex".into()))?;
        let arr: [u8; 32] = pk_bytes
            .try_into()
            .map_err(|_| ChatError::BadKey("public_key_hex must be 32 bytes".into()))?;
        if !crypto::valid_public_key(&arr) {
            return Err(ChatError::BadKey(
                "refusing off-curve or small-order Ed25519 public key".into(),
            ));
        }
        let dir = if elsewhere {
            self.keys_dir().join("public")
        } else {
            self.keys_dir()
        };
        fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{seat}.json"));
        let doc = KeyFileDoc {
            public_key_hex: pk_hex.to_lowercase(),
            created_at: Some(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs_f64(),
            ),
            extra: BTreeMap::new(),
        };
        atomic_write(&path, &serde_json::to_vec(&doc)?)?;
        Ok(path)
    }

    fn own_seat_keys_dir(&self) -> Option<PathBuf> {
        let dir = match self.settings().lookup("seats.key_dir") {
            Some(Value::String(s)) if s.is_empty() => return None,
            Some(Value::String(s)) => s,
            _ => "keys".to_string(),
        };
        let base = if Path::new(&dir).is_absolute() { PathBuf::from(dir) } else { self.fleet_global().join(dir) };
        Some(base)
    }

/// own-stamp: fold: the keyring walk folds the identity inline Load keyring: `keys/public/*.json` overlaid by `keys/*.json` (dotfile-safe, symlink-safe), then the estate's own key files where a fresh install keeps them: a seat's key under `seats.key_dir` (when not the same directory as `keys/`), and the front's administrator key `<state root>/admin-key.json` (keys.rs, never in a keys dir).
    pub fn load_keyring(&self) -> BTreeMap<String, String> {
        use std::os::unix::fs::MetadataExt;
        let cache = KEYRING_CACHE.get_or_init(Default::default);
        let keys_dir = self.keys_dir();
        let mut dirs = vec![keys_dir.join("public"), keys_dir.clone()];
        if let Some(own) = self.own_seat_keys_dir() {
            let same = own == keys_dir
                || matches!((fs::canonicalize(&own), fs::canonicalize(&keys_dir)), (Ok(a), Ok(b)) if a == b);
            if !same {
                dirs.push(own.join("public"));
                dirs.push(own);
            }
        }
        const TAG_ADMIN: u8 = 100;
        const TAG_UNIT: u8 = 101;
        const TAG_UNIT_MAP: u8 = 102;
        let stamp_of = |st: &fs::Metadata| KeyStamp(
            st.dev(), st.ino(), st.size(), st.mtime(), st.mtime_nsec(), st.ctime(), st.ctime_nsec(),
        );
        let mut current: BTreeMap<(u8, String), KeyStamp> = BTreeMap::new();
        for (idx, dir) in dirs.iter().enumerate() {
            let Ok(entries) = fs::read_dir(dir) else {
                continue;
            };
            for fname in entries
                .filter_map(|e| e.ok().and_then(|d| d.file_name().into_string().ok()))
                .filter(|n| n.ends_with(".json") && !n.starts_with('.'))
            {
                if let Ok(st) = fs::symlink_metadata(dir.join(&fname)) {
                    if st.file_type().is_file() {
                        current.insert((idx as u8, fname), stamp_of(&st));
                    }
                }
            }
        }
        // The front's administrator key at `<state root>/admin-key.json`, under the ring name `admin` (its `from`).
        let admin_key = self.global_dir.join("admin-key.json");
        if let Ok(st) = fs::symlink_metadata(&admin_key) {
            if st.file_type().is_file() {
                current.insert((TAG_ADMIN, "admin.json".to_string()), stamp_of(&st));
            }
        }
        let (unit_dir, unit_map) = (self.fleet_global().join("unit-keys"), self.fleet_global().join("unit-identities.json"));
        let units = fs::read_dir(&unit_dir).into_iter().flatten().filter_map(|e| e.ok().and_then(|d| d.file_name().into_string().ok()));
        for fname in units.filter(|n| n.ends_with(".json") && !n.starts_with('.')) {
            if let Some(st) = fs::symlink_metadata(unit_dir.join(&fname)).ok().filter(|st| st.file_type().is_file()) {
                current.insert((TAG_UNIT, fname), stamp_of(&st));
            }
        }
        if let Ok(st) = fs::symlink_metadata(&unit_map) {
            current.insert((TAG_UNIT_MAP, String::new()), stamp_of(&st));   // a service enrolled under another name reads as that name at once
        }
        let prev = match cache.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&keys_dir) {
            Some((f, r)) if f.len() == current.len() && f.iter().all(|(k, (st, _))| current.get(k) == Some(st)) => {
                return r.clone();
            }
            Some((f, _)) => f.clone(),
            None => BTreeMap::new(),
        };
        // A map that is not read, or only in part, names nobody: its services' rows read BAD-SIG.
        let named: Value = fleetd_infra::fs::read_no_follow(&unit_map, 4 << 20, false).ok().filter(|(_, cut)| !cut).and_then(|(b, _)| serde_json::from_slice(&b).ok()).unwrap_or_default();
        let (mut new_files, mut ring) = (BTreeMap::new(), BTreeMap::new());
        for (key, stamp) in current {
            let parsed = match prev.get(&key) {
                Some((old, pkh)) if *old == stamp => pkh.clone(),
                _ => match key.0 {
                    TAG_ADMIN => read_key_pkh(&admin_key),
                    TAG_UNIT => read_key_pkh(&unit_dir.join(&key.1)),
                    TAG_UNIT_MAP => None,
                    idx => read_key_pkh(&dirs[idx as usize].join(&key.1)),
                },
            };
            let stem = key.1.strip_suffix(".json").unwrap_or_default();
            let holder = if key.0 == TAG_UNIT {
                let unit = &named["units"][stem];
                unit["key"].as_str().filter(|at| Path::new(at) == unit_dir.join(&key.1)).and_then(|_| unit["name"].as_str())
            } else {
                // The public half of a key its seat no longer signs with (fleetd-seats duty/key_renew.rs): `<seat>@<its first 12 letters>`.
                Some(stem.rsplit_once('@').filter(|(_, cut)| cut.len() == 12 && parsed.as_deref().is_some_and(|key| key.starts_with(cut))).map_or(stem, |(seat, _)| seat))
            };
            if let (Some(pkh), Some(holder)) = (&parsed, holder) {
                ring.insert(pkh.clone(), holder.to_owned());
            }
            new_files.insert(key, (stamp, parsed));
        }
        cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(keys_dir, (new_files, ring.clone()), KEYRING_CACHE_MAX);
        ring
    }

    pub fn load_machine_key_states(&self) -> Result<BTreeMap<String, String>> {
        crate::machinekey::states(&self.global_dir)
    }

    /// Verify a single raw JSON row value against keyring, machine keys, and optional actor aliases.
    pub fn verify_row_value(
        &self,
        raw: &Value,
        ring: &BTreeMap<String, String>,
        machine_states: &BTreeMap<String, String>,
        aliases: &BTreeMap<String, BTreeSet<String>>,
    ) -> (String, Option<String>) {
        const VERIFY_MEMO_CAP: usize = 8_192;
        let memo_cap = VERIFY_MEMO_CAP;
        let mut canon_buf = Vec::with_capacity(256);
        self.verify_row_value_with_memo(raw, ring, machine_states, aliases, memo_cap, &mut canon_buf)
    }

    fn verify_row_value_with_memo(
        &self,
        raw: &Value,
        ring: &BTreeMap<String, String>,
        machine_states: &BTreeMap<String, String>,
        aliases: &BTreeMap<String, BTreeSet<String>>,
        memo_cap: usize,
        canon_buf: &mut Vec<u8>,
    ) -> (String, Option<String>) {
        let Some(obj) = raw.as_object() else {
            return (STATE_BAD_SIG.into(), Some("row is not an object".into()));
        };
        let Some(ks_val) = obj.get("ksig") else {
            return (STATE_UNSIGNED.into(), None);
        };
        if ks_val.is_null() {
            return (STATE_UNSIGNED.into(), None);
        }
        let Some(ks_obj) = ks_val.as_object() else {
            return (
                STATE_BAD_SIG.into(),
                Some("the signature field is malformed".into()),
            );
        };
        let Some(ks_v) = ks_obj
            .get("v")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
        else {
            return (
                STATE_BAD_SIG.into(),
                Some("the signature field is malformed".into()),
            );
        };
        let (Some(ks_pk), Some(ks_sig)) = (
            ks_obj.get("pk").and_then(Value::as_str),
            ks_obj.get("sig").and_then(Value::as_str),
        ) else {
            return (
                STATE_BAD_SIG.into(),
                Some("the signature field is malformed".into()),
            );
        };
        if ks_obj.get("at").is_some_and(|a| !a.is_null() && a.as_u64().is_none()) || ks_v != KSIG_VERSION {
            return (
                STATE_BAD_SIG.into(),
                Some("the signature field is malformed".into()),
            );
        }
        let pk_hex = ks_pk.to_lowercase();
        let sig_hex = ks_sig.to_lowercase();
        let (Some(pk_vec), Some(sig_vec)) = (
            crypto::hex_decode_lower(&pk_hex),
            crypto::hex_decode_lower(&sig_hex),
        ) else {
            return (
                STATE_BAD_SIG.into(),
                Some("the signature field is not hex".into()),
            );
        };
        let (Ok(pk), Ok(sig)) = (
            <[u8; 32]>::try_from(pk_vec.as_slice()),
            <[u8; 64]>::try_from(sig_vec.as_slice()),
        ) else {
            return (
                STATE_BAD_SIG.into(),
                Some("the signature field has wrong length".into()),
            );
        };
        if canonical_row_bytes_into(raw, canon_buf).is_err() {
            return (
                STATE_BAD_SIG.into(),
                Some("the row does not canonicalize".into()),
            );
        }
        if !verify_ed25519_memo(&pk, canon_buf, &sig, memo_cap) {
            return (
                STATE_BAD_SIG.into(),
                Some(format!(
                    "the signature does not verify under {}",
                    &pk_hex[..16]
                )),
            );
        }

        let from = obj
            .get("from")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_lowercase();

        if let Some(holder) = ring.get(&pk_hex) {
            let holder_norm = holder.trim().to_lowercase();
            let allowed = aliases.get(&holder_norm);
            let matches_holder =
                from == holder_norm || allowed.is_some_and(|set| set.contains(&from));
            if !matches_holder {
                return (
                    STATE_BAD_SIG.into(),
                    Some(format!(
                        "key {} is {holder}'s, the row claims {from}",
                        &pk_hex[..16]
                    )),
                );
            }
            return (STATE_VERIFIED.into(), Some(holder.clone()));
        }

        // Fall back to resident machine key ledger.
        match machine_states.get(&pk_hex).map(String::as_str) {
            None => (
                STATE_BAD_SIG.into(),
                Some(format!("key {} is no local profile's", &pk_hex[..16])),
            ),
            Some(MACHINE_KEY_REVOKED) => (
                STATE_BAD_SIG.into(),
                Some(format!(
                    "key {} is this machine's revoked key",
                    &pk_hex[..16]
                )),
            ),
            Some(MACHINE_KEY_CURRENT | MACHINE_KEY_RETIRED) => {
                if !is_machine(&from) {
                    return (
                        STATE_BAD_SIG.into(),
                        Some(format!(
                            "key {} is this machine's bot key, and the row claims {from}",
                            &pk_hex[..16]
                        )),
                    );
                }
                (STATE_VERIFIED.into(), Some(format!("machine:{from}")))
            }
            Some(other) => (
                STATE_BAD_SIG.into(),
                Some(format!("key {} has unknown state {other}", &pk_hex[..16])),
            ),
        }
    }

    pub fn verify_room(&self, room: &str, pinned_path: Option<&Path>) -> VerifySummary {
        self.verify_room_since(room, pinned_path, None)
    }

    /// Like [`Self::verify_room`], optionally restricting `BAD-SIG` findings to rows whose
    /// timestamp is at or after `since_ts` (epoch seconds). Chain `MISMATCH` findings and rows
    /// with unparseable timestamps are always counted (fail-closed).
    pub fn verify_room_since(
        &self,
        room: &str,
        pinned_path: Option<&Path>,
        since_ts: Option<f64>,
    ) -> VerifySummary {
        self.verify_room_with_posture(room, pinned_path, since_ts, false)
    }

    pub(crate) fn verify_room_with_posture(
        &self,
        room: &str,
        pinned_path: Option<&Path>,
        since_ts: Option<f64>,
        flag_unsigned_keyed: bool,
    ) -> VerifySummary {
        let (resolved, owned_path) = match pinned_path {
            Some(p) => (room.to_string(), p.to_path_buf()),
            None => match self.resolve_dm_target(room) {
                Ok(r) => {
                    let p = self.room_path(&r);
                    (r, p)
                }
                Err(e) => {
                    return VerifySummary {
                        room: room.to_string(),
                        rows: 0,
                        verified: 0,
                        unsigned: 0,
                        bad_sig: 0,
                        mismatch: 0,
                        ok: 0,
                        legacy: 0,
                        chain_unsigned: 0,
                        fault: Some(e.to_string()),
                        exit_code: RC_UNKNOWN,
                        findings: Vec::new(),
                    };
                }
            },
        };
        let path = owned_path.as_path();
        let ring = self.load_keyring();
        let machine_states = match self.load_machine_key_states() {
            Ok(m) => m,
            Err(e) => {
                return VerifySummary {
                    room: resolved,
                    rows: 0,
                    verified: 0,
                    unsigned: 0,
                    bad_sig: 0,
                    mismatch: 0,
                    ok: 0,
                    legacy: 0,
                    chain_unsigned: 0,
                    fault: Some(e.to_string()),
                    exit_code: RC_UNKNOWN,
                    findings: Vec::new(),
                };
            }
        };
        let aliases = crate::roster::load_alias_map(self);
        let keyed_senders: std::collections::HashSet<String> = if flag_unsigned_keyed {
            let mut s: std::collections::HashSet<String> =
                ring.values().map(|n| n.trim().to_lowercase()).collect();
            for holder in ring.values() {
                if let Some(set) = aliases.get(&holder.trim().to_lowercase()) {
                    s.extend(set.iter().cloned());
                }
            }
            s
        } else {
            std::collections::HashSet::new()
        };

        let mut opts = OpenOptions::new();
        opts.read(true);
        let bytes = match fleetd_infra::fs::open_no_follow(path, &mut opts, true).and_then(|mut f| {
            let mut buf = Vec::new();
            f.read_to_end(&mut buf)?;
            Ok(buf)
        }) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return VerifySummary {
                    room: resolved,
                    rows: 0,
                    verified: 0,
                    unsigned: 0,
                    bad_sig: 0,
                    mismatch: 0,
                    ok: 0,
                    legacy: 0,
                    chain_unsigned: 0,
                    fault: None,
                    exit_code: RC_CLEAN,
                    findings: Vec::new(),
                };
            }
            Err(_) => {
                return VerifySummary {
                    room: resolved,
                    rows: 0,
                    verified: 0,
                    unsigned: 0,
                    bad_sig: 0,
                    mismatch: 0,
                    ok: 0,
                    legacy: 0,
                    chain_unsigned: 0,
                    fault: Some("unreadable".into()),
                    exit_code: RC_UNKNOWN,
                    findings: Vec::new(),
                };
            }
        };

        let mut summary = VerifySummary {
            room: resolved,
            rows: 0,
            verified: 0,
            unsigned: 0,
            bad_sig: 0,
            mismatch: 0,
            ok: 0,
            legacy: 0,
            chain_unsigned: 0,
            fault: None,
            exit_code: RC_CLEAN,
            findings: Vec::new(),
        };

        const VERIFY_MEMO_CAP: usize = 8_192;
        let memo_cap = VERIFY_MEMO_CAP;
        let mut canon_buf = Vec::with_capacity(512);

        for raw_line in bytes.split(|&b| b == b'\n') {
            if raw_line.iter().all(|b| b.is_ascii_whitespace()) {
                continue;
            }
            let text = match std::str::from_utf8(raw_line) {
                Ok(s) => s,
                Err(_) => {
                    summary.fault = Some("undecodable".into());
                    continue;
                }
            };
            let val: Value = match serde_json::from_str::<Value>(text) {
                Ok(v) if v.is_object() => v,
                _ => {
                    if summary.fault.is_none() {
                        summary.fault = Some("torn-rows".into());
                    }
                    continue;
                }
            };
            let row: ChatRow = match serde_json::from_value(val.clone()) {
                Ok(r) => r,
                Err(_) => {
                    if summary.fault.is_none() {
                        summary.fault = Some("torn-rows".into());
                    }
                    continue;
                }
            };

            summary.rows += 1;
            let within_window = match since_ts {
                None => true,
                Some(cutoff) => {
                    let row_ts = fleetd_infra::time::UtcTimestamp::parse_iso_utc(row.ts.trim())
                        .map(fleetd_infra::time::UtcTimestamp::as_unix_f64)
                        .or_else(|| row.ts.trim().parse::<f64>().ok().filter(|x| x.is_finite()))
                        .or_else(|| row.ksig.as_ref().and_then(|k| k.at).map(|ns| (ns as f64) / 1e9));
                    row_ts.is_none_or(|t| t >= cutoff)
                }
            };
            let (ksig_state, ksig_detail) = self.verify_row_value_with_memo(
                &val,
                &ring,
                &machine_states,
                &aliases,
                memo_cap,
                &mut canon_buf,
            );
            let bad_sig_in_window = ksig_state == STATE_BAD_SIG && within_window;
            match ksig_state.as_str() {
                STATE_VERIFIED => summary.verified += 1,
                STATE_UNSIGNED => summary.unsigned += 1,
                _ if within_window => summary.bad_sig += 1,
                _ => {}
            }

            let stored = row.payload.clone();
            let redacted =
                (row.redacted.is_some() || row.redacted_quote.unwrap_or(false)) && stored.is_none();
            let mut want = String::new();
            let chain_state = if row.chain.is_none() || redacted {
                "unsigned"
            } else if row.is_verdict() && row.is_reply() {
                want = payload_for(&row);
                "MISMATCH"
            } else if let Some(ref s) = stored {
                want = payload_for(&row);
                if s == &want {
                    "ok"
                } else {
                    "MISMATCH"
                }
            } else if row.is_reply() || row.is_verdict() {
                want = payload_for(&row);
                "MISMATCH"
            } else {
                "legacy"
            };
            match chain_state {
                "MISMATCH" => summary.mismatch += 1,
                "ok" => summary.ok += 1,
                "legacy" => summary.legacy += 1,
                _ => summary.chain_unsigned += 1,
            }

            let unsigned_keyed_in_window = flag_unsigned_keyed
                && ksig_state == STATE_UNSIGNED
                && row.redacted.is_none()
                && !row.redacted_quote.unwrap_or(false)
                && within_window
                && keyed_senders.contains(&row.from.trim().to_lowercase());
            if bad_sig_in_window || unsigned_keyed_in_window || chain_state == "MISMATCH" {
                if want.is_empty() {
                    want = payload_for(&row);
                }
                summary.findings.push(VerifyRowResult {
                    n: summary.rows,
                    from: dsan(&row.from),
                    state: chain_state.to_string(),
                    payload: want,
                    stored,
                    reply_to: row.reply_to.clone(),
                    ksig: ksig_state,
                    ksig_detail: ksig_detail.map(|d| dsan(&d)),
                });
            }
        }

        summary.exit_code = if summary.fault.is_some() {
            RC_UNKNOWN
        } else if summary.bad_sig > 0 || summary.mismatch > 0 {
            RC_FINDING
        } else {
            RC_CLEAN
        };
        summary
    }

    /// Incrementally verify a room file against a preloaded [`VerifyContext`] and per-room
    /// [`RoomVerifyCursor`].
    ///
    /// - Unchanged `(dev, ino, len, mtime, ctime)` with matching `ctx.fingerprint`: performs
    ///   **0 bytes read, 0 JSON parses, and 0 Ed25519 verifications**, only pruning aged-out
    ///   `bad_sigs` older than `since_ts`.
    /// - Append-only growth (`dev/ino` match, `len > cursor.offset`, matching suffix proof of up to
    ///   `proof_bytes` immediately before `cursor.offset`): seeks straight to `cursor.offset` and
    ///   verifies only newly appended lines.
    /// - Cold start, cursor reset (truncation, rotation, rewrite, suffix-proof mismatch, or
    ///   keyring change), or a cursor that has aged past `since_ts`: when `since_ts` is set and the
    ///   remaining span exceeds `FAST_SEEK_MIN_SPAN`, fast-seeks / binary-searches by row timestamp
    ///   past pre-cutoff history (`cutoff - 300 s` safety margin), while failing closed on any
    ///   corrupt, torn, oversized, or unparseable line inside the window.
    /// - Separates this call's remaining pass byte budget (`pass_budget_bytes`, which may be `0`
    ///   to defer changed rooms without reading them) from the configured per-lane maximum budget
    ///   (`lane_max_bytes`, used for oversized-row faults): stops cleanly at a line boundary so the
    ///   caller sees `!cursor.caught_up()` (UNKNOWN backlog, never a premature GREEN) until EOF is
    ///   reached.
    #[allow(clippy::too_many_arguments)]
    pub fn verify_room_incremental_bounded(
        &self,
        room: &str,
        ctx: &VerifyContext,
        since_ts: Option<f64>,
        proof_bytes: usize,
        pass_budget_bytes: u64,
        lane_max_bytes: u64,
        cursor: &mut RoomVerifyCursor,
    ) -> IncrementalRoomVerdict {
        let resolved = match self.resolve_dm_target(room) {
            Ok(r) => r,
            Err(e) => {
                return IncrementalRoomVerdict {
                    fault: Some(e.to_string()),
                    ..IncrementalRoomVerdict::default()
                };
            }
        };
        let path = self.room_path(&resolved);
        let md = match fs::symlink_metadata(&path) {
            Ok(m) if m.file_type().is_file() => m,
            Ok(_) => {
                return IncrementalRoomVerdict {
                    fault: Some("unreadable".into()),
                    ..IncrementalRoomVerdict::default()
                };
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                *cursor = RoomVerifyCursor::default();
                return IncrementalRoomVerdict::default();
            }
            Err(_) => {
                return IncrementalRoomVerdict {
                    fault: Some("unreadable".into()),
                    ..IncrementalRoomVerdict::default()
                };
            }
        };

        let stat = FileStamp::from_meta(&md);
        if cursor.initialized
            && cursor.stat == stat
            && cursor.offset == stat.len
            && cursor.ctx_fingerprint == ctx.fingerprint
        {
            cursor.prune_bad_sigs(since_ts);
            return cursor.verdict();
        }

        if pass_budget_bytes == 0 {
            cursor.prune_bad_sigs(since_ts);
            let mut v = cursor.verdict();
            v.deferred = true;
            return v;
        }

        let mut opts = OpenOptions::new();
        opts.read(true);
        let mut file = match fleetd_infra::fs::open_no_follow(&path, &mut opts, true) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                *cursor = RoomVerifyCursor::default();
                return IncrementalRoomVerdict::default();
            }
            Err(_) => {
                return IncrementalRoomVerdict {
                    fault: Some("unreadable".into()),
                    ..IncrementalRoomVerdict::default()
                };
            }
        };
        let fmd = match file.metadata() {
            Ok(m) if m.is_file() => m,
            _ => {
                return IncrementalRoomVerdict {
                    fault: Some("unreadable".into()),
                    ..IncrementalRoomVerdict::default()
                };
            }
        };
        let fstat = FileStamp::from_meta(&fmd);
        let mut bytes_read = 0u64;

        // Append-only fast path requires same (dev, ino), strict growth (`len > offset`),
        // unchanged keyring fingerprint, no prior fault, and exact suffix-proof match.
        let mut can_append = cursor.initialized
            && cursor.stat.dev == fstat.dev
            && cursor.stat.ino == fstat.ino
            && fstat.len > cursor.offset
            && cursor.ctx_fingerprint == ctx.fingerprint
            && cursor.fault.is_none();

        if can_append && cursor.offset > 0 {
            let plen = cursor.proof_tail.len() as u64;
            if plen == 0 || cursor.offset < plen {
                can_append = false;
            } else {
                let mut check_buf = vec![0u8; cursor.proof_tail.len()];
                let ok = file
                    .seek(SeekFrom::Start(cursor.offset - plen))
                    .and_then(|_| file.read_exact(&mut check_buf))
                    .is_ok();
                if ok {
                    bytes_read = bytes_read.saturating_add(plen);
                }
                if !ok || check_buf != cursor.proof_tail {
                    can_append = false;
                }
            }
        }

        if !can_append {
            cursor.reset();
        }

        let lane_cap = lane_max_bytes.max(MIN_LANE_CAP_BYTES);
        let room_budget = pass_budget_bytes.min(lane_cap);

        // Fast-seek past pre-cutoff history on cold start, reset, or when an existing cursor has
        // aged past the rolling `since_ts` window.
        let mut start_offset = cursor.offset;
        let mut probed = 0u64;
        let mut seek_converged = true;
        if let Some(cutoff) = since_ts {
            let needs_seek = !cursor.window_reached
                || cursor
                    .last_row_ts
                    .is_some_and(|t| t < cutoff - FAST_SEEK_SLACK_S);
            if needs_seek
                && fstat.len.saturating_sub(start_offset) > FAST_SEEK_TAIL_CHUNK as u64
                && lane_cap >= FAST_SEEK_TAIL_CHUNK as u64
            {
                let probe_cap = room_budget.saturating_sub(bytes_read);
                let min_probe = if fstat.len.saturating_sub(start_offset) > FAST_SEEK_MIN_SPAN {
                    FAST_SEEK_MIN_SPAN
                } else {
                    FAST_SEEK_TAIL_CHUNK as u64
                };
                if probe_cap < min_probe && pass_budget_bytes < lane_cap {
                    cursor.prune_bad_sigs(since_ts);
                    let mut v = cursor.verdict();
                    v.bytes_read = bytes_read;
                    v.deferred = true;
                    return v;
                }
                let (sought, p, converged) =
                    seek_window_start(&mut file, start_offset, fstat.len, cutoff, probe_cap);
                probed = p;
                bytes_read = bytes_read.saturating_add(p);
                seek_converged = converged;
                if sought > start_offset {
                    start_offset = sought;
                }
                if converged {
                    cursor.window_reached = true;
                    cursor.last_row_ts = None;
                }
            } else {
                cursor.window_reached = true;
            }
        }

        let verify_budget = room_budget.saturating_sub(probed);
        let mut new_offset = start_offset;
        let mut consumed_any = false;
        let mut deferred = false;

        if !seek_converged {
            deferred = true;
        } else if new_offset < fstat.len {
            if verify_budget == 0 {
                deferred = true;
            } else {
                if file.seek(SeekFrom::Start(new_offset)).is_err() {
                    return IncrementalRoomVerdict {
                        fault: Some("unreadable".into()),
                        bytes_read,
                        ..IncrementalRoomVerdict::default()
                    };
                }

                let mut reader = BufReader::with_capacity(64 * 1024, (&mut file).take(verify_budget));
                let mut line_buf: Vec<u8> = Vec::with_capacity(2048);
                let mut canon_buf: Vec<u8> = Vec::with_capacity(2048);

                loop {
                    line_buf.clear();
                    let n = match reader.read_until(b'\n', &mut line_buf) {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(_) => {
                            cursor.fault = Some("unreadable".into());
                            break;
                        }
                    };
                    bytes_read = bytes_read.saturating_add(n as u64);
                    let ends_nl = line_buf.last() == Some(&b'\n');
                    let hit_budget = !ends_nl && (new_offset + n as u64) < fstat.len;
                    if hit_budget {
                        if !consumed_any {
                            if verify_budget >= lane_cap {
                                cursor.fault = Some(format!(
                                    "oversized chat row exceeds cursor_bytes ({lane_cap})"
                                ));
                            } else {
                                deferred = true;
                            }
                        }
                        break;
                    }
                    let trimmed = if ends_nl { &line_buf[..n - 1] } else { &line_buf[..n] };
                    if trimmed.iter().all(|b| b.is_ascii_whitespace()) {
                        new_offset += n as u64;
                        consumed_any = true;
                        continue;
                    }
                    let text = match std::str::from_utf8(trimmed) {
                        Ok(s) => s,
                        Err(_) => {
                            if ends_nl {
                                cursor.fault = Some("undecodable".into());
                                new_offset += n as u64;
                                consumed_any = true;
                            } else {
                                cursor.fault = Some("undecodable".into());
                                break;
                            }
                            continue;
                        }
                    };
                    let val: Value = match serde_json::from_str::<Value>(text) {
                        Ok(v) if v.as_object().is_some_and(validate_chat_row_object) => v,
                        _ => {
                            if cursor.fault.is_none() {
                                cursor.fault = Some("torn-rows".into());
                            }
                            if ends_nl {
                                new_offset += n as u64;
                                consumed_any = true;
                                continue;
                            }
                            // Leave cursor before an incomplete trailing fragment so a later append re-reads it.
                            break;
                        }
                    };
                    let Some(obj) = val.as_object() else {
                        unreachable!();
                    };
                    new_offset += n as u64;
                    consumed_any = true;

                    let ts = obj.get("ts").and_then(Value::as_str).unwrap_or("");
                    let ksig_at = obj
                        .get("ksig")
                        .and_then(Value::as_object)
                        .and_then(|k| k.get("at"))
                        .and_then(Value::as_u64);
                    let row_ts = parse_ts_fields(ts, ksig_at);
                    if row_ts.is_some() {
                        cursor.last_row_ts = row_ts;
                    }
                    let within_window = since_ts.is_none_or(|cutoff| row_ts.is_none_or(|t| t >= cutoff));
                    let from = obj.get("from").and_then(Value::as_str).unwrap_or("");

                    if within_window && obj.get("ksig").is_some_and(|v| !v.is_null()) {
                        let (ksig_state, _) = self.verify_row_value_with_memo(
                            &val,
                            &ctx.ring,
                            &ctx.machine_states,
                            &ctx.aliases,
                            ctx.verify_memo_cap,
                            &mut canon_buf,
                        );
                        if ksig_state == STATE_BAD_SIG {
                            cursor.push_bad_sig(row_ts, dsan(from));
                        }
                    }

                    let stored_payload = obj.get("payload").and_then(Value::as_str);
                    let redacted = (obj.get("redacted").is_some_and(|v| !v.is_null())
                        || obj.get("redacted_quote").and_then(Value::as_bool).unwrap_or(false))
                        && stored_payload.is_none();
                    if within_window && obj.get("chain").is_some_and(|v| !v.is_null()) && !redacted {
                        let fields = payload_fields_from_obj(obj);
                        let is_mismatch = if fields.is_verdict() && fields.is_reply() {
                            true
                        } else if let Some(s) = stored_payload {
                            s != fields.compute()
                        } else {
                            fields.is_reply() || fields.is_verdict()
                        };
                        if is_mismatch {
                            cursor.push_mismatch(dsan(from));
                        }
                    }
                }
                drop(reader);
            }
        }

        let want_proof = proof_bytes.clamp(1, 4096).min(new_offset as usize);
        let mut proof_tail = vec![0u8; want_proof];
        if want_proof > 0 {
            let start = new_offset - want_proof as u64;
            if file.seek(SeekFrom::Start(start)).is_err() || file.read_exact(&mut proof_tail).is_err() {
                proof_tail.clear();
            } else {
                bytes_read = bytes_read.saturating_add(want_proof as u64);
            }
        }

        cursor.stat = fstat;
        cursor.offset = new_offset;
        cursor.proof_tail = proof_tail;
        cursor.ctx_fingerprint = ctx.fingerprint;
        cursor.initialized = true;
        cursor.prune_bad_sigs(since_ts);
        let mut verdict = cursor.verdict();
        verdict.bytes_read = bytes_read;
        verdict.deferred = deferred;
        verdict
    }
}

fn verify_ed25519_memo(pk: &[u8; 32], body: &[u8], sig: &[u8; 64], cap: usize) -> bool {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    type MemoKey = ([u8; 32], [u8; 64], [u8; 32]);
    static MEMO: OnceLock<Mutex<HashMap<MemoKey, bool>>> = OnceLock::new();
    if cap == 0 {
        return crypto::ed25519_verify(pk, body, sig);
    }
    let key = (*pk, *sig, crypto::sha256(&[body]));
    let lock = MEMO.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = lock.lock() {
        if let Some(&cached) = guard.get(&key) {
            return cached;
        }
    }
    let verified = crypto::ed25519_verify(pk, body, sig);
    if let Ok(mut guard) = lock.lock() {
        if guard.len() >= cap {
            guard.clear();
        }
        guard.insert(key, verified);
    }
    verified
}

const FAST_SEEK_MIN_SPAN: u64 = 16 * 1024;
const FAST_SEEK_SLACK_S: f64 = 300.0;
const FAST_SEEK_TAIL_CHUNK: usize = 4096;
const FAST_SEEK_PROBE_STEP: usize = 4096;
/// Geometric growth factor when widening a single fast-seek line probe read up to
/// `FAST_SEEK_LINE_PROBE_MAX`: doubling bounds probe reads to `O(log(line_len / step))`.
const FAST_SEEK_PROBE_GROWTH: usize = 2;
const FAST_SEEK_LINE_PROBE_MAX: usize = 64 * 1024;
const FAST_SEEK_MAX_ITERS: usize = 48;
/// Floor for `lane_max_bytes` so a caller passing `0` still allows a bounded 1-byte cap
/// rather than dividing/stalling on a zero cap.
const MIN_LANE_CAP_BYTES: u64 = 1;

#[derive(Deserialize)]
struct RowTsProbe {
    ts: String,
    #[serde(default)]
    ksig: Option<KsigAtProbe>,
}

#[derive(Deserialize)]
struct KsigAtProbe {
    #[serde(default)]
    at: Option<u64>,
}

fn parse_ts_fields(ts: &str, ksig_at: Option<u64>) -> Option<f64> {
    let trimmed = ts.trim();
    fleetd_infra::time::UtcTimestamp::parse_iso_utc(trimmed)
        .map(fleetd_infra::time::UtcTimestamp::as_unix_f64)
        .or_else(|| trimmed.parse::<f64>().ok().filter(|x| x.is_finite()))
        .or_else(|| ksig_at.map(|ns| (ns as f64) / 1e9))
}

fn parse_line_ts_fast(line: &[u8]) -> Option<f64> {
    let probe: RowTsProbe = serde_json::from_slice(line).ok()?;
    parse_ts_fields(&probe.ts, probe.ksig.and_then(|k| k.at))
}

fn read_chunk_at(file: &mut File, offset: u64, len: usize, buf: &mut Vec<u8>) -> Option<usize> {
    buf.clear();
    if len == 0 {
        return Some(0);
    }
    if file.seek(SeekFrom::Start(offset)).is_err() {
        return None;
    }
    if (&mut *file).take(len as u64).read_to_end(buf).is_err() {
        return None;
    }
    Some(buf.len())
}

/// Probe the first complete non-empty `\n`-terminated line at or after `range.0` within
/// `[range.0, range.1]`. When `at_line_boundary` is false, skips past the first `\n`.
/// Returns `Ok(Some((line_ts, next_line_offset)))`, `Ok(None)` if no complete line fits within
/// `max_read`, or `Err(())` on I/O error.
fn probe_complete_line_at(
    file: &mut File,
    range: (u64, u64),
    at_line_boundary: bool,
    max_read: usize,
    buf: &mut Vec<u8>,
    bytes_read: &mut u64,
) -> std::result::Result<Option<(Option<f64>, u64)>, ()> {
    let (pos, limit) = range;
    let span = limit.saturating_sub(pos);
    let cap = span.min(max_read as u64) as usize;
    if cap == 0 {
        return Ok(None);
    }
    if file.seek(SeekFrom::Start(pos)).is_err() {
        return Err(());
    }
    buf.clear();
    let mut target = cap.min(FAST_SEEK_PROBE_STEP);
    loop {
        let need = target.saturating_sub(buf.len());
        if need == 0 {
            return Ok(None);
        }
        let before = buf.len();
        if (&mut *file).take(need as u64).read_to_end(buf).is_err() {
            return Err(());
        }
        let got = buf.len() - before;
        *bytes_read = bytes_read.saturating_add(got as u64);
        let eof_or_cap = got < need || buf.len() >= cap;

        let mut cursor = if at_line_boundary {
            0usize
        } else if let Some(nl) = buf.iter().position(|&b| b == b'\n') {
            nl + 1
        } else {
            if eof_or_cap {
                return Ok(None);
            }
            target = target.saturating_mul(FAST_SEEK_PROBE_GROWTH).min(cap);
            continue;
        };
        while cursor < buf.len() {
            let Some(rel_nl) = buf[cursor..].iter().position(|&b| b == b'\n') else {
                break;
            };
            let end = cursor + rel_nl;
            let trimmed = &buf[cursor..end];
            let next_off = pos + (end + 1) as u64;
            if trimmed.iter().all(|b| b.is_ascii_whitespace()) {
                cursor = end + 1;
                continue;
            }
            return Ok(Some((parse_line_ts_fast(trimmed), next_off)));
        }
        if eof_or_cap {
            return Ok(None);
        }
        target = target.saturating_mul(FAST_SEEK_PROBE_GROWTH).min(cap);
    }
}

/// Fast-seek inside `[base_offset, file_len]` to a safe line-start offset at or before the first
/// row whose timestamp is `>= cutoff - FAST_SEEK_SLACK_S`.
///
/// Returns `(new_offset, probe_bytes_read, converged)`. Fail-closed: any I/O error, corrupt/torn
/// line, oversized line, or unparseable timestamp never advances `lo` past that line.
fn seek_window_start(
    file: &mut File,
    base_offset: u64,
    file_len: u64,
    cutoff: f64,
    max_probe_bytes: u64,
) -> (u64, u64, bool) {
    if !cutoff.is_finite()
        || file_len <= base_offset
        || file_len - base_offset <= FAST_SEEK_TAIL_CHUNK as u64
    {
        return (base_offset, 0, true);
    }
    if max_probe_bytes < FAST_SEEK_TAIL_CHUNK as u64 {
        return (base_offset, 0, false);
    }
    let seek_target = cutoff - FAST_SEEK_SLACK_S;
    let mut bytes_read = 0u64;
    let mut buf = Vec::with_capacity(FAST_SEEK_TAIL_CHUNK);

    // 1. Tail probe: if the final complete `\n`-terminated line is strictly older than
    //    `seek_target`, the entire remaining span is outside the rolling window -> jump to EOF.
    let tail_len = (file_len - base_offset)
        .min(FAST_SEEK_TAIL_CHUNK as u64)
        .min(max_probe_bytes) as usize;
    let tail_start = file_len - tail_len as u64;
    if let Some(got) = read_chunk_at(file, tail_start, tail_len, &mut buf) {
        bytes_read = bytes_read.saturating_add(got as u64);
        if got > 0 && buf.last() == Some(&b'\n') {
            let mut end = got;
            while end > 0 && buf[end - 1].is_ascii_whitespace() {
                end -= 1;
            }
            if end > 0 {
                let line_slice = match buf[..end].iter().rposition(|&b| b == b'\n') {
                    Some(nl) => Some(&buf[nl + 1..end]),
                    None if tail_start == base_offset => Some(&buf[..end]),
                    None => None,
                };
                if let Some(last_line) = line_slice {
                    if let Some(ts) = parse_line_ts_fast(last_line) {
                        if ts < seek_target {
                            return (file_len, bytes_read, true);
                        }
                    }
                }
            }
        }
    } else {
        return (base_offset, bytes_read, true);
    }

    // Small active rooms (`<= FAST_SEEK_MIN_SPAN`) verify sequentially without binary-search probes.
    if file_len - base_offset <= FAST_SEEK_MIN_SPAN {
        return (base_offset, bytes_read, true);
    }

    // 2. Head probe at `base_offset`: if the first line is already inside the window (or
    //    unparseable), stop immediately and verify sequentially from `base_offset`.
    let head_rem = max_probe_bytes.saturating_sub(bytes_read);
    if head_rem < FAST_SEEK_PROBE_STEP as u64 {
        return (base_offset, bytes_read, false);
    }
    let head_budget = head_rem.min(FAST_SEEK_LINE_PROBE_MAX as u64) as usize;
    let mut lo = match probe_complete_line_at(
        file,
        (base_offset, file_len),
        true,
        head_budget,
        &mut buf,
        &mut bytes_read,
    ) {
        Ok(Some((Some(ts), next_off))) if ts < seek_target => next_off,
        _ => return (base_offset, bytes_read, true),
    };

    // 3. Binary search on `[lo, hi]` keeping `lo` on a verified line boundary strictly before the
    //    window and `hi` at or before the first in-window or unparseable line.
    let mut hi = file_len;
    let mut converged = true;
    for _ in 0..FAST_SEEK_MAX_ITERS {
        if hi.saturating_sub(lo) <= FAST_SEEK_MIN_SPAN {
            break;
        }
        let rem = max_probe_bytes.saturating_sub(bytes_read);
        if rem < FAST_SEEK_PROBE_STEP as u64 {
            converged = false;
            break;
        }
        let mid = lo + (hi - lo) / 2;
        let step_budget = rem.min(FAST_SEEK_LINE_PROBE_MAX as u64) as usize;
        match probe_complete_line_at(file, (mid, hi), false, step_budget, &mut buf, &mut bytes_read)
        {
            Ok(Some((Some(ts), next_off))) if ts < seek_target => {
                if next_off <= lo {
                    break;
                }
                lo = next_off;
            }
            Ok(Some(_)) => {
                hi = mid;
            }
            Ok(None) | Err(()) => {
                break;
            }
        }
    }

    (lo, bytes_read, converged)
}

/// Preloaded keyring, machine key states, and alias map shared across all rooms in one pass.
#[derive(Debug, Clone)]
pub struct VerifyContext {
    pub ring: BTreeMap<String, String>,
    pub machine_states: BTreeMap<String, String>,
    pub aliases: std::sync::Arc<BTreeMap<String, BTreeSet<String>>>,
    pub fingerprint: [u8; 32],
    verify_memo_cap: usize,
}

impl VerifyContext {
    pub fn load(store: &ChatStore) -> Result<Self> {
        let ring = store.load_keyring();
        let machine_states = store.load_machine_key_states()?;
        let aliases = crate::roster::load_alias_map(store);
        const VERIFY_MEMO_CAP: usize = 8_192;
        let verify_memo_cap = VERIFY_MEMO_CAP;
        let mut h = crypto::Sha256Running::new();
        h.update(b"ring\0");
        for (k, v) in &ring {
            h.update(k.as_bytes());
            h.update(b"=");
            h.update(v.as_bytes());
            h.update(b"\n");
        }
        h.update(b"machine\0");
        for (k, v) in &machine_states {
            h.update(k.as_bytes());
            h.update(b"=");
            h.update(v.as_bytes());
            h.update(b"\n");
        }
        h.update(b"aliases\0");
        for (k, vs) in aliases.iter() {
            h.update(k.as_bytes());
            h.update(b":");
            for v in vs {
                h.update(v.as_bytes());
                h.update(b",");
            }
            h.update(b"\n");
        }
        let hex = h.hexdigest();
        let mut fingerprint = [0u8; 32];
        if let Some(bytes) = crypto::hex_decode_lower(&hex) {
            if bytes.len() == 32 {
                fingerprint.copy_from_slice(&bytes);
            }
        }
        Ok(Self {
            ring,
            machine_states,
            aliases,
            fingerprint,
            verify_memo_cap,
        })
    }
}

/// Summary verdict from [`ChatStore::verify_room_incremental_bounded`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IncrementalRoomVerdict {
    pub bad_sig: usize,
    pub mismatch: usize,
    pub fault: Option<String>,
    /// File bytes read (suffix proof, timestamp-seek probes, and verified payload) during this call.
    pub bytes_read: u64,
    /// True when this call stopped or skipped reading because the pass byte budget was exhausted.
    pub deferred: bool,
}

const MAX_TRACKED_FINDINGS_PER_ROOM: usize = 512;

/// Per-room incremental verification cursor (kept in memory by `IncidentEngine`; never serialized).
#[derive(Debug, Clone, Default)]
pub struct RoomVerifyCursor {
    initialized: bool,
    stat: FileStamp,
    offset: u64,
    proof_tail: Vec<u8>,
    ctx_fingerprint: [u8; 32],
    bad_sigs: Vec<(Option<f64>, String)>,
    mismatches: Vec<String>,
    mismatch_overflow: usize,
    fault: Option<String>,
    window_reached: bool,
    last_row_ts: Option<f64>,
}

impl RoomVerifyCursor {
    fn reset(&mut self) {
        self.initialized = false;
        self.offset = 0;
        self.proof_tail.clear();
        self.bad_sigs.clear();
        self.mismatches.clear();
        self.mismatch_overflow = 0;
        self.fault = None;
        self.window_reached = false;
        self.last_row_ts = None;
    }

    fn push_bad_sig(&mut self, ts: Option<f64>, from: String) {
        if self.bad_sigs.len() >= MAX_TRACKED_FINDINGS_PER_ROOM {
            self.bad_sigs.remove(0);
        }
        self.bad_sigs.push((ts, from));
    }

    fn push_mismatch(&mut self, from: String) {
        if self.mismatches.len() >= MAX_TRACKED_FINDINGS_PER_ROOM {
            self.mismatch_overflow = self.mismatch_overflow.saturating_add(1);
        } else {
            self.mismatches.push(from);
        }
    }

    fn prune_bad_sigs(&mut self, since_ts: Option<f64>) {
        if let Some(cutoff) = since_ts {
            self.bad_sigs.retain(|(ts, _)| ts.is_none_or(|t| t >= cutoff));
        }
    }

    fn verdict(&self) -> IncrementalRoomVerdict {
        IncrementalRoomVerdict {
            bad_sig: self.bad_sigs.len(),
            mismatch: self.mismatches.len().saturating_add(self.mismatch_overflow),
            fault: self.fault.clone(),
            bytes_read: 0,
            deferred: false,
        }
    }

    /// True once the cursor has consumed the room file through its last measured EOF byte.
    pub fn caught_up(&self) -> bool {
        self.initialized && self.offset >= self.stat.len
    }

}

/// Atomic file write via temp file in same directory + rename.
pub(crate) fn atomic_write_ino(path: &Path, data: &[u8]) -> Result<u64> {
    use std::os::unix::fs::MetadataExt;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let rand = crypto::random_bytes::<6>()
        .map(|b| crypto::hex_encode(&b))
        .unwrap_or_else(|_| "tmp".into());
    let tmp = path.with_extension(format!("tmp.{rand}"));
    let ino = {
        let mut f = File::create(&tmp)?;
        f.write_all(data)?;
        f.flush()?;
        f.metadata()?.ino()
    };
    fs::rename(&tmp, path)?;
    Ok(ino)
}

pub fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    atomic_write_ino(path, data).map(|_| ())
}

const KEYRING_CACHE_MAX: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq)]
struct KeyStamp(u64, u64, u64, i64, i64, i64, i64);


type KeyringFiles = BTreeMap<(u8, String), (KeyStamp, Option<String>)>;
type RingCache = std::sync::Mutex<crate::statkey::Lru<PathBuf, (KeyringFiles, BTreeMap<String, String>)>>;
static KEYRING_CACHE: std::sync::OnceLock<RingCache> = std::sync::OnceLock::new();

fn read_key_pkh(path: &Path) -> Option<String> {
    // fail-open-allow: unreadable or malformed key file is skipped rather than poisoning the whole keyring
    let Ok(bytes) = fleetd_infra::fs::read_regular(path) else {
        return None;
    };
    let doc = serde_json::from_slice::<KeyFileDoc>(&bytes).ok()?;
    let pkh = doc.public_key_hex.to_lowercase();
    (pkh.len() == 64 && crypto::hex_decode_lower(&pkh).is_some()).then_some(pkh)
}

#[cfg(all(test, unix))]
mod fail_open_wave7_tests {
    use super::*;

    #[test]
    fn fail_open_wave7_chat_store_refuses_symlinks() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-store-w7-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = ChatStore::new(dir.join("chat"), dir.join("global"));
        store.ensure_dirs().unwrap();

        let out_redir = dir.join("out_redir");
        fs::write(&out_redir, "dm-b\n").unwrap();
        std::os::unix::fs::symlink(&out_redir, store.dm_redirect_path("dm-a")).unwrap();
        let r_redir = store.read_dm_redirect("dm-a");

        let pub_dir = store.keys_dir().join("public");
        fs::create_dir_all(&pub_dir).unwrap();
        let out_key = dir.join("out_key.json");
        let pk = "a".repeat(64);
        fs::write(&out_key, serde_json::json!({ "public_key_hex": pk }).to_string()).unwrap();
        std::os::unix::fs::symlink(&out_key, pub_dir.join("alice.json")).unwrap();
        let ring = store.load_keyring();

        let out_room = dir.join("out_room.jsonl");
        fs::write(&out_room, "").unwrap();
        std::os::unix::fs::symlink(&out_room, store.room_path("room")).unwrap();
        let summary = store.verify_room("room", None);

        let _ = fs::remove_dir_all(&dir);
        assert!(r_redir.is_err(), "read_dm_redirect must refuse symlink: {r_redir:?}");
        assert!(ring.is_empty(), "load_keyring must refuse symlinked key: {ring:?}");
        assert_eq!(summary.exit_code, RC_UNKNOWN, "verify_room must refuse symlinked room: {summary:?}");
    }

    #[test]
    fn verify_row_value_honours_chat_signing_verify_memo_cap_zero_and_positive() {
        let dir = std::env::temp_dir().join(format!("g5-chat-vmemo-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let store = ChatStore::new(dir.join("chat"), &dir);
        let seed = [7u8; 32];
        let pk_hex = crypto::hex_encode(&crypto::ed25519_public_key(&seed));
        let mut row = ChatRow::new("2026-12-17T00:00:00Z", "alice", "hello");
        sign_row(&mut row, &seed).unwrap();
        let val = serde_json::to_value(&row).unwrap();
        let mut ring = BTreeMap::new();
        ring.insert(pk_hex, "alice".to_string());
        let machine_states = BTreeMap::new();
        let aliases = BTreeMap::new();

        // cap = 0 remembers nothing and still verifies
        let mut canon = Vec::new();
        let (st0, _) = store.verify_row_value_with_memo(&val, &ring, &machine_states, &aliases, 0, &mut canon);
        assert_eq!(st0, STATE_VERIFIED);

        // positive cap caches and verifies identically
        let (st1, _) = store.verify_row_value(&val, &ring, &machine_states, &aliases);
        let (st2, _) = store.verify_row_value(&val, &ring, &machine_states, &aliases);
        assert_eq!(st1, STATE_VERIFIED);
        assert_eq!(st2, STATE_VERIFIED);
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod incremental_seek_tests {
    use super::*;

    fn make_signed_line(ts: &str, id: &str, text: &str, seed: &[u8; 32], tamper_payload: bool) -> String {
        let mut row = ChatRow::new(ts, "alice", text);
        row.id = Some(id.into());
        row.chain = Some(1);
        row.payload = Some(if tamper_payload {
            "chat:b2b:0000000000000000000000000000000000000000000000000000000000000000".into()
        } else {
            payload_for(&row)
        });
        sign_row(&mut row, seed).unwrap();
        format!("{}\n", serde_json::to_string(&row).unwrap())
    }

    #[test]
    fn verify_room_incremental_fast_seeks_multi_mb_history_and_catches_in_window_faults() {
        let dir = std::env::temp_dir().join(format!("g5-chat-fast-seek-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = ChatStore::new(dir.join("chat"), &dir);
        store.ensure_dirs().unwrap();

        let seed = [0x42u8; 32];
        let pk_hex = crypto::hex_encode(&crypto::ed25519_public_key(&seed));
        store.install_public_key("alice", &pk_hex, false).unwrap();
        let ctx = VerifyContext::load(&store).unwrap();

        let now = 1_797_451_200.0;
        let cutoff = now - 86_400.0;
        let old_line = make_signed_line("2026-11-16T00:00:00Z", "111111111111", &"a".repeat(820), &seed, false);
        let new_line = make_signed_line("2026-12-16T19:30:00Z", "222222222222", &"r".repeat(820), &seed, false);

        // 1. Multi-MB room (>3 MiB ancient history + 20 recent rows) finishes on pass 1 while
        //    reading only a small fraction of the file.
        let mut clean_buf = String::with_capacity(3_000 * old_line.len() + 20 * new_line.len());
        for _ in 0..3_000 {
            clean_buf.push_str(&old_line);
        }
        for _ in 0..20 {
            clean_buf.push_str(&new_line);
        }
        let clean_len = clean_buf.len() as u64;
        assert!(clean_len > 3 * (1 << 20), "fixture must exceed 3 MiB, got {clean_len}");
        fs::write(store.room_path("room-big"), &clean_buf).unwrap();

        let mut cur = RoomVerifyCursor::default();
        let v1 = store.verify_room_incremental_bounded(
            "room-big",
            &ctx,
            Some(cutoff),
            256,
            1 << 20,
            1 << 20,
            &mut cur,
        );
        assert!(cur.caught_up(), "fast-seek must catch up in one pass: offset={} len={clean_len}", cur.offset);
        assert_eq!(cur.offset, clean_len);
        assert_eq!(v1.bad_sig, 0);
        assert_eq!(v1.mismatch, 0);
        assert_eq!(v1.fault, None);
        assert!(
            v1.bytes_read < clean_len / 10,
            "fast-seek must read <10% of multi-MB room, read {} / {clean_len}",
            v1.bytes_read
        );

        // Steady-state pass reads 0 bytes.
        let v1_steady = store.verify_room_incremental_bounded(
            "room-big",
            &ctx,
            Some(cutoff),
            256,
            1 << 20,
            1 << 20,
            &mut cur,
        );
        assert_eq!(v1_steady.bytes_read, 0);

        // 2. Multi-MB room with tampered BAD-SIG, chain MISMATCH, and torn JSON inside the 24h window:
        //    fast-seek skips >24h history and preserves exact fail-closed detection inside the window.
        let forged_bad_sig = serde_json::json!({
            "ts": "2026-12-16T19:45:00Z",
            "from": "alice",
            "id": "badbadbadbad",
            "text": "forged recent row",
            "ksig": {"v": 1, "pk": &pk_hex, "sig": "deadbeef"}
        });
        let mismatch_line = make_signed_line("2026-12-16T19:46:00Z", "333333333333", "tampered chain", &seed, true);
        let mut bad_buf = String::with_capacity(clean_buf.len() + 2048);
        bad_buf.push_str(&clean_buf);
        bad_buf.push_str(&format!("{forged_bad_sig}\n"));
        bad_buf.push_str(&mismatch_line);
        bad_buf.push_str("{broken torn line inside window\n");
        let bad_len = bad_buf.len() as u64;
        fs::write(store.room_path("room-tampered"), &bad_buf).unwrap();

        let mut bad_cur = RoomVerifyCursor::default();
        let v_bad = store.verify_room_incremental_bounded(
            "room-tampered",
            &ctx,
            Some(cutoff),
            256,
            1 << 20,
            1 << 20,
            &mut bad_cur,
        );
        assert!(bad_cur.caught_up());
        assert_eq!(v_bad.bad_sig, 1, "must catch BAD-SIG inside 24h window: {v_bad:?}");
        assert_eq!(v_bad.mismatch, 1, "must catch chain MISMATCH inside 24h window: {v_bad:?}");
        assert_eq!(
            v_bad.fault.as_deref(),
            Some("torn-rows"),
            "must preserve fail-closed torn-rows fault inside 24h window: {v_bad:?}"
        );
        assert!(
            v_bad.bytes_read < bad_len / 10,
            "tampered multi-MB room must still read <10% of file, read {} / {bad_len}",
            v_bad.bytes_read
        );

        // 3. Multi-MB inactive room (all rows >24h old) jumps directly to EOF in one tail probe.
        let mut old_only = String::with_capacity(2_500 * old_line.len());
        for _ in 0..2_500 {
            old_only.push_str(&old_line);
        }
        let old_len = old_only.len() as u64;
        fs::write(store.room_path("room-inactive"), &old_only).unwrap();
        let mut old_cur = RoomVerifyCursor::default();
        let v_old = store.verify_room_incremental_bounded(
            "room-inactive",
            &ctx,
            Some(cutoff),
            256,
            1 << 20,
            1 << 20,
            &mut old_cur,
        );
        assert!(old_cur.caught_up());
        assert_eq!(old_cur.offset, old_len);
        assert_eq!(v_old.bad_sig, 0);
        assert!(
            v_old.bytes_read <= 8192,
            "inactive multi-MB room should finish in one tail probe + proof, read {}",
            v_old.bytes_read
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_room_incremental_bounded_caps_total_bytes_across_many_rooms() {
        let dir = std::env::temp_dir().join(format!("g5-chat-pass-budget-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = ChatStore::new(dir.join("chat"), &dir);
        store.ensure_dirs().unwrap();

        let seed = [0x55u8; 32];
        let pk_hex = crypto::hex_encode(&crypto::ed25519_public_key(&seed));
        store.install_public_key("alice", &pk_hex, false).unwrap();
        let ctx = VerifyContext::load(&store).unwrap();

        let now = 1_797_451_200.0;
        let cutoff = now - 86_400.0;
        let recent_line = make_signed_line("2026-12-16T19:30:00Z", "444444444444", &"x".repeat(820), &seed, false);

        // 20 rooms x ~100 KiB of recent rows (~2 MiB total inside the 24h window).
        let room_names: Vec<String> = (0..20usize).map(|i| format!("room-{i:02}")).collect();
        let mut body = String::with_capacity(95 * recent_line.len());
        for _ in 0..95 {
            body.push_str(&recent_line);
        }
        for name in &room_names {
            fs::write(store.room_path(name), &body).unwrap();
        }

        let pass_budget: u64 = 256 * 1024;
        let mut cursors: BTreeMap<String, RoomVerifyCursor> = BTreeMap::new();
        let mut caught_up_pass = None;

        for pass in 1..=16usize {
            let mut left = pass_budget;
            let mut total_read = 0u64;
            let mut any_deferred = false;
            let mut all_caught = true;
            for name in &room_names {
                let cur = cursors.entry(name.clone()).or_default();
                let v = store.verify_room_incremental_bounded(
                    name,
                    &ctx,
                    Some(cutoff),
                    256,
                    left,
                    pass_budget,
                    cur,
                );
                left = left.saturating_sub(v.bytes_read);
                total_read = total_read.saturating_add(v.bytes_read);
                assert_eq!(v.bad_sig, 0);
                assert_eq!(v.mismatch, 0);
                assert_eq!(v.fault, None, "pass {pass} room {name} unexpected fault: {v:?}");
                if v.deferred {
                    any_deferred = true;
                }
                if !cur.caught_up() {
                    all_caught = false;
                }
            }
            assert!(
                total_read <= pass_budget + 4096,
                "pass {pass} read {total_read} bytes, exceeding bounded pass budget {pass_budget}"
            );
            if pass == 1 {
                assert!(any_deferred && !all_caught, "pass 1 over ~2 MiB recent rooms must defer past 256 KiB budget");
            }
            if all_caught {
                caught_up_pass = Some(pass);
                break;
            }
        }
        assert!(caught_up_pass.is_some(), "bounded passes must converge all 20 rooms to caught_up");

        // Follow-up steady-state pass reads 0 bytes across all 20 rooms.
        let mut steady_read = 0u64;
        for name in &room_names {
            let cur = cursors.entry(name.clone()).or_default();
            let v = store.verify_room_incremental_bounded(
                name,
                &ctx,
                Some(cutoff),
                256,
                pass_budget,
                pass_budget,
                cur,
            );
            steady_read = steady_read.saturating_add(v.bytes_read);
            assert!(!v.deferred && cur.caught_up());
        }
        assert_eq!(steady_read, 0, "steady-state pass must read 0 bytes");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_room_incremental_small_inactive_room_skips_via_tail_probe() {
        let dir = std::env::temp_dir().join(format!("g5-chat-small-inactive-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = ChatStore::new(dir.join("chat"), &dir);
        store.ensure_dirs().unwrap();

        let seed = [0x33u8; 32];
        let pk_hex = crypto::hex_encode(&crypto::ed25519_public_key(&seed));
        store.install_public_key("alice", &pk_hex, false).unwrap();
        let ctx = VerifyContext::load(&store).unwrap();

        let now = 1_797_451_200.0;
        let cutoff = now - 86_400.0;
        let old_line = make_signed_line("2026-11-16T00:00:00Z", "111111111111", &"z".repeat(820), &seed, false);

        // ~10 KiB inactive room (strictly under FAST_SEEK_MIN_SPAN = 16 KiB).
        let mut small_old = String::new();
        for _ in 0..10 {
            small_old.push_str(&old_line);
        }
        let len = small_old.len() as u64;
        assert!(len > 8192 && len < FAST_SEEK_MIN_SPAN, "fixture must sit between 8 KiB and 16 KiB, got {len}");
        fs::write(store.room_path("small-inactive"), &small_old).unwrap();

        let mut cur = RoomVerifyCursor::default();
        let v = store.verify_room_incremental_bounded(
            "small-inactive",
            &ctx,
            Some(cutoff),
            256,
            1 << 20,
            1 << 20,
            &mut cur,
        );
        assert!(cur.caught_up());
        assert_eq!(cur.offset, len);
        assert_eq!(v.bad_sig, 0);
        assert_eq!(v.mismatch, 0);
        assert_eq!(v.fault, None);
        assert!(
            v.bytes_read <= FAST_SEEK_TAIL_CHUNK as u64 + 256,
            "small inactive room must jump straight to EOF via tail probe (<= {} B), read {} / {len}",
            FAST_SEEK_TAIL_CHUNK as u64 + 256,
            v.bytes_read
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn canonical_row_bytes_streaming_matches_canonicalize_value_byte_for_byte() {
        let val: Value = serde_json::json!({
            "z": 1,
            "a": {"d": [true, null, {"y": "héllo", "x": 42}], "b": ""},
            "ksig": {"v": 1, "pk": "aa", "sig": "bb"},
            "from": "alice",
            "ts": "2026-12-18T10:00:00Z",
            "reply_to": null
        });
        let got = canonical_row_bytes(&val).unwrap();
        let mut expected_obj = Map::new();
        for (k, v) in val.as_object().unwrap() {
            if k != "ksig" {
                expected_obj.insert(k.clone(), canonicalize_value(v));
            }
        }
        let mut expected = KSIG_DOMAIN.to_vec();
        expected.extend_from_slice(&serde_json::to_vec(&Value::Object(expected_obj)).unwrap());
        assert_eq!(got, expected);
    }

    #[test]
    fn single_pass_verify_matches_chat_row_schema_and_chain_checks() {
        // Validate exact schema parity between validate_chat_row_object and serde_json::from_str::<ChatRow>.
        let samples = [
            r#"{"ts":"2026-12-18T10:00:00Z","from":"alice","text":"hi"}"#,
            r#"{"ts":"2026-12-18T10:00:00Z","from":"alice","to":["bob"],"chain":1,"payload":"chat:b2b:abc"}"#,
            r#"{"ts":"2026-12-18T10:00:00Z","from":"alice","ksig":{"v":1,"pk":"aa","sig":"bb","at":123}}"#,
            r#"{"ts":"2026-12-18T10:00:00Z","from":"alice","ksig":null,"redacted":null,"chain":null}"#,
            r#"{"ts":"2026-12-18T10:00:00Z","from":"alice","redacted":{"by":"ops","at":"2026-12-18T10:00:00Z","because":"pii"}}"#,
            r#"{"ts":"2026-12-18T10:00:00Z"}"#,
            r#"{"from":"alice"}"#,
            r#"{"ts":123,"from":"alice"}"#,
            r#"{"ts":"2026-12-18T10:00:00Z","from":"alice","chain":"not-u64"}"#,
            r#"{"ts":"2026-12-18T10:00:00Z","from":"alice","to":[1,2]}"#,
            r#"{"ts":"2026-12-18T10:00:00Z","from":"alice","ksig":{"v":"bad","pk":"aa","sig":"bb"}}"#,
            r#"{"ts":"2026-12-18T10:00:00Z","from":"alice","ksig":{"v":1,"pk":"aa","sig":"bb","at":"bad"}}"#,
            r#"{"ts":"2026-12-18T10:00:00Z","from":"alice","redacted":{"by":"ops"}}"#,
        ];
        for s in samples {
            let v: Value = serde_json::from_str(s).unwrap();
            let via_struct = serde_json::from_str::<ChatRow>(s).is_ok();
            let via_fast = v.as_object().is_some_and(validate_chat_row_object);
            assert_eq!(via_fast, via_struct, "schema mismatch on {s}");
            if via_struct {
                let row: ChatRow = serde_json::from_str(s).unwrap();
                let obj = v.as_object().unwrap();
                let fields = payload_fields_from_obj(obj);
                assert_eq!(fields.is_reply(), row.is_reply(), "is_reply mismatch on {s}");
                assert_eq!(fields.is_verdict(), row.is_verdict(), "is_verdict mismatch on {s}");
                assert_eq!(fields.compute(), payload_for(&row), "payload mismatch on {s}");
            }
        }
    }

    #[test]
    fn resolve_chat_store_prefers_bound_then_live_front_then_coincident_and_confines_setting() {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("chat-resolve-{}-{stamp}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        // Coincident root (no fleetd-front subdir): falls back to <global>/chat.
        let s0 = resolve_chat_store(&root, None);
        assert_eq!(s0.chat_dir, root.join("chat"));
        assert_eq!(s0.global_dir, root);
        assert_eq!(s0.settings_root(), root.as_path());

        // Split-root estate (<global>/fleetd-front exists): resolves <global>/fleetd-front/chat.
        let front = root.join(FRONT_STATE_DIR);
        fs::create_dir_all(&front).unwrap();
        let s1 = resolve_chat_store(&root, None);
        assert_eq!(s1.chat_dir, front.join("chat"));
        assert_eq!(s1.global_dir, front);
        assert_eq!(s1.settings_root(), root.as_path());

        // Custom confined fleetd.chat_dir is honored beneath fleetd-front; escaping paths fall back to "chat".
        fs::write(root.join("settings.json"), r#"{"fleetd.chat_dir":"talk"}"#).unwrap();
        assert_eq!(resolve_chat_store(&root, None).chat_dir, front.join("talk"));
        fs::write(root.join("settings.json"), r#"{"fleetd.chat_dir":"../escape"}"#).unwrap();
        assert_eq!(resolve_chat_store(&root, None).chat_dir, front.join("chat"));

        // Explicit front-bound (chat_dir, state_root) always wins.
        let bound_chat = root.join("custom-bus");
        let bound_state = root.join("custom-state");
        let s2 = resolve_chat_store(&root, Some((&bound_chat, &bound_state)));
        assert_eq!(s2.chat_dir, bound_chat);
        assert_eq!(s2.global_dir, bound_state);
        assert_eq!(s2.settings_root(), root.as_path());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn address_dm_text_prefixes_seat_once_and_makes_machine_dm_deliverable() {
        assert_eq!(address_dm_text("seat-b", "[ACT] task/1 is yours now"), "@seat-b [ACT] task/1 is yours now");
        assert_eq!(address_dm_text("seat-b", "@seat-b [ACT] already addressed"), "@seat-b [ACT] already addressed");
        assert_eq!(address_dm_text("seat-b", "@SEAT-B: hi"), "@SEAT-B: hi");
        assert_eq!(address_dm_text("seat-b", "@seat-b2 not me"), "@seat-b @seat-b2 not me");

        let settings = crate::settings::Settings::new(Path::new("/nonexistent-store-for-tests"));
        let scope = crate::deliverable::Scope::default();
        let lane = dm_room("seat-b");
        let bare = serde_json::json!({"from": "goal-steps", "text": "[ACT] task/1 is yours now"});
        assert!(
            !crate::deliverable::deliverable(&settings, bare.as_object().unwrap(), "seat-b", &lane, &scope, false, true),
            "control: bare machine DM without @seat is not deliverable"
        );
        let addressed = serde_json::json!({"from": "goal-steps", "text": address_dm_text("seat-b", "[ACT] task/1 is yours now")});
        assert!(
            crate::deliverable::deliverable(&settings, addressed.as_object().unwrap(), "seat-b", &lane, &scope, false, true),
            "addressed machine DM must be deliverable to seat-b"
        );
    }
}
