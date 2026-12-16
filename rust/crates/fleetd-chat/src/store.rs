//! Canonical paths, `.dm-redirect` resolution, `O_APPEND` torn-newline repair,
//! byte-exact `arc-chat-row/1\n` Ed25519 `ksig` signing/verification, keyring &
//! `machine-keys.json`, 72 `SUBSYSTEMS`, and `verify` (RC 0/1/3).

use crate::error::{ChatError, Result, RC_CLEAN, RC_FINDING, RC_UNKNOWN};
use crate::types::{ChatRow, Ksig, SigVerdict, VerifyRowResult, VerifySummary};
use fleetd_infra::crypto;
pub use fleetd_infra::crypto::{blake2b, blake2b_hex};
use fleetd_infra::fs::LockGuard;
use fleetd_infra::time::UtcTimestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
/// ASCII RS (`\x1e`): field separator matching Gen3 `fleetd/chatread/read.py::FIELD_SEP`.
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

/// All 67 Gen3 machine subsystem senders (`chatread/machine.py` SENDERS).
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
    // STATUS (62: gen3's 60 + gen5 front-internal `autoswitch` and `calibrate`, divergence d9-front-status-senders-autoswitch-calibrate).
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

pub fn is_verify_sender(name: &str) -> bool {
    sender_class(name) == Some(SenderClass::Verify)
}

// ---------------------------------------------------------------------------
// RFC 7693 BLAKE2b framing checksum & chain digest helper (unkeyed, 1..=64 bytes)
// Matches Gen3 `hashlib.blake2b(data, digest_size=n)` until `blake2` is vendored.
// ---------------------------------------------------------------------------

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

/// Strictly increasing server commit timestamp in nanoseconds since Unix epoch,
/// stamped into `ksig.at` under the room lock after signing (matching Gen3 `post.commit_stamp`).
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

/// Canonical room/file slug matching Gen3 `fleetd/pk.py::slug(s, cap=60)`:
/// replace each char outside `[A-Za-z0-9_-]` with `-`, strip leading/trailing `-`,
/// lowercase, cap at 60 chars, default `"default"`.
pub fn slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(60));
    for ch in raw.chars() {
        out.push(if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            ch
        } else {
            '-'
        });
    }
    let out = out.trim_matches('-').to_lowercase();
    let out: String = out.chars().take(60).collect();
    if out.is_empty() {
        "default".to_string()
    } else {
        out
    }
}

/// Exact-token seat key matching Gen3 `fleetd/chatread/names.py::_seat_key`:
/// always `<slug(seat)>-<blake2b(casefold(seat), 4 bytes -> 8 hex)>`.
pub fn seat_key(seat: &str) -> String {
    let hash = blake2b_hex(seat.to_lowercase().as_bytes(), 4);
    format!("{}-{hash}", slug(seat))
}

/// Canonical DM room name `dm-<seat_key>`.
pub fn dm_room(to: &str) -> String {
    format!("{DM_PREFIX}{}", seat_key(to))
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

/// Byte-exact `arc-chat-row/1\n` || canonical_json(row without `ksig`).
pub fn canonical_row_bytes(row: &Value) -> Result<Vec<u8>> {
    let obj = row
        .as_object()
        .ok_or_else(|| ChatError::InvalidInput("chat row must be a JSON object".into()))?;
    let mut stripped = Map::new();
    for (k, v) in obj {
        if k != "ksig" {
            stripped.insert(k.clone(), canonicalize_value(v));
        }
    }
    let body = serde_json::to_vec(&Value::Object(stripped))?;
    let mut out = Vec::with_capacity(KSIG_DOMAIN.len() + body.len());
    out.extend_from_slice(KSIG_DOMAIN);
    out.extend_from_slice(&body);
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
        extra: BTreeMap::new(),
    });
    Ok(())
}

/// Injective field encoding matching Gen3 `fleetd/chatread/read.py::_reply_field`:
/// escape `\` first, then literal RS (`\x1e`) as `\x1e`.
fn reply_field(s: &str) -> String {
    s.replace('\\', "\\\\").replace(FIELD_SEP, "\\x1e")
}

/// NFC-normalized 32-byte BLAKE2b hex digest matching Gen3 `fleetd/chatread/signing.py::_b2b`.
fn b2b_nfc(s: &str) -> String {
    let normalized = fleetd_infra::text::normalize_nfc(s);
    blake2b_hex(normalized.as_bytes(), 32)
}

/// Compute chain payload digest for a row (`chat:b2b:`, `chat:reply:b2b:`, `chat:verdict:b2b:`, `chat:react:b2b:`)
/// matching Gen3 `fleetd/chatread/signing.py::payload_for` byte-for-byte.
pub fn payload_for(row: &ChatRow) -> String {
    if let Some(react) = row.react.as_deref().filter(|s| !s.is_empty()) {
        let verb = if row.un.unwrap_or(false) {
            "unreact"
        } else {
            "react"
        };
        let joined = [
            reply_field(verb),
            reply_field(row.tts.as_deref().unwrap_or("")),
            reply_field(row.tfrom.as_deref().unwrap_or("")),
            reply_field(react),
            reply_field(row.from.as_str()),
        ]
        .join(FIELD_SEP);
        return format!("{REACT_TAG}{}", b2b_nfc(&joined));
    }
    let body = row.text.as_deref().unwrap_or("");
    if row.is_verdict() {
        let joined = [
            reply_field(row.vlane.as_deref().unwrap_or("")),
            reply_field(row.vtip.as_deref().unwrap_or("")),
            reply_field(row.vrid.as_deref().unwrap_or("")),
            reply_field(row.vref.as_deref().unwrap_or("")),
            reply_field(body),
        ]
        .join(FIELD_SEP);
        return format!("{VERDICT_TAG}{}", b2b_nfc(&joined));
    }
    if row.is_reply() {
        let mut fields = vec![
            reply_field(row.reply_to.as_deref().unwrap_or("")),
            reply_field(row.rts.as_deref().unwrap_or("")),
            reply_field(row.rfrom.as_deref().unwrap_or("")),
        ];
        if let Some(rt) = row.rtext.as_deref() {
            fields.push(reply_field(rt));
        }
        fields.push(reply_field(body));
        let joined = fields.join(FIELD_SEP);
        return format!("{REPLY_TAG}{}", b2b_nfc(&joined));
    }
    format!("{CHAT_TAG}{}", b2b_nfc(body))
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
    pub fn new(chat_dir: impl Into<PathBuf>, global_dir: impl Into<PathBuf>) -> Self {
        Self { chat_dir: chat_dir.into(), global_dir: global_dir.into(), settings_root: None }
    }

    /// Override the directory `settings.json` is read from when the front's state root (`global_dir`)
    /// sits beneath the estate's `_global` directory (`<global>/fleetd-front`).
    pub fn with_settings_root(mut self, settings_root: impl Into<PathBuf>) -> Self { self.settings_root = Some(settings_root.into()); self }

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

    /// A seat's delivery cursor: gen3 `cursor._cursor_path`'s name, through the one cursor module that owns it.
    pub fn cursor_path(&self, room: &str, seat: &str) -> PathBuf {
        crate::cursor::cursor_path(self, room, seat, None, false)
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

    /// Acquire the exclusive room lock, waiting at most `chat.shared_lock_wait_s` (gen3's own patience for a lock it
    /// shares with the old release's writers).
    pub fn room_lock(&self, room: &str) -> Result<RoomLockGuard> {
        let wait = fleetd_infra::time::safe_duration_secs(self.settings().number("chat.shared_lock_wait_s"));
        self.room_lock_until(room, Instant::now() + wait)
    }

    /// Hold the lock file `<state>/lock/<name>` (gen3 paths.lock_path), waiting at most `chat.shared_lock_wait_s`.
    pub fn named_lock(&self, name: &str) -> Result<RoomLockGuard> {
        let path = self.state_path(LOCK_FAMILY, name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let settings = self.settings();
        let deadline =
            Instant::now() + fleetd_infra::time::safe_duration_secs(settings.number("chat.shared_lock_wait_s"));
        let poll = Duration::from_millis(settings.int("chat.lock_poll_ms").max(1) as u64);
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
        let poll = Duration::from_millis(self.settings().int("chat.lock_poll_ms").max(1) as u64);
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

    /// THE FLEET GLOBAL DIR (`<fleet home>/_global`): where gen3 keeps `<global>/.state/...` (the owner's record, the recut
    /// records, the break-glass and beacon ledgers) and the release estate. It is the settings root the front binds; `global_dir`
    /// is the front's state root, `<global>/fleetd-front` under the routed default, and holds none of these (12-11, row
    /// a682e70b9587: ack read the owner's record under `fleetd-front/.state`). Unbound, the two coincide.
    pub fn fleet_global(&self) -> &Path { self.settings_root() }

    /// The estate's chat journal, `<fleet _global>/journal` (gen3 compose.py `Flusher(fleet_global/journal)`): the rooms'
    /// one durable copy, shared with gen3's writer and its `.chat-flush.json` marks. It sits under the settings root, which
    /// the front binds to the estate's `_global` dir; the front's state root (`global_dir`, `_global/fleetd-front`) is not
    /// it (12-08: the front flushed into `fleetd-front/journal`, which no restore or reader looks at).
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

    /// Read a single `.dm-redirect.<slug>` hop. Returns `Ok(None)` on proven absence.
    pub fn read_dm_redirect(&self, room: &str) -> Result<Option<String>> {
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
        let mut target = slug(room);
        let mut seen = BTreeSet::new();
        for _hop in 0..ROOM_SCAN_CAP {
            if !target.starts_with(DM_PREFIX) {
                return Ok(target);
            }
            if !seen.insert(target.clone()) {
                return Err(ChatError::RedirectLoop(target));
            }
            match self.read_dm_redirect(&target)? {
                None => return Ok(target),
                Some(next) => target = next,
            }
        }
        Err(ChatError::RedirectDepth(target))
    }

    /// Refuse a new row whose stored line (`line`, its newline included) passes the room line bound every room reader holds a
    /// line to (`fleetd_infra::lines::LINE_MAX_BYTES`), before the room changes: both room writers (this store's append and
    /// postop's signed append) call it on the final encoded row, so the poster hears the refusal and no row is half
    /// accepted. The stored line can pass the bound under a request the front's frame bound admits: a row stores its text's
    /// @mentions again as `to` (codex d15e138f / 57d83a7f).
    pub fn check_row_line(line: &[u8]) -> std::result::Result<(), String> {
        let bound = fleetd_infra::lines::LINE_MAX_BYTES;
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
        if let Some(ref mut ks) = row.ksig {
            ks.at = Some(commit_stamp());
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
        file.flush()?;
        if sync {
            file.sync_data()?;
        }
        Ok(path)
    }

    /// Append one JSONL row using `O_APPEND` under the room lock with `ksig.at` stamp and torn-newline repair.
    pub fn append_row(&self, room: &str, row: &ChatRow) -> Result<PathBuf> {
        let resolved = self.resolve_dm_target(room)?;
        let _lock = self.room_lock(&resolved)?;
        let mut owned = row.clone();
        self.append_row_locked(&resolved, &mut owned, false)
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

    /// Where a seat's own key file lives: `seats.key_dir` as gen3 reads it (`keys_in`, outbox.rs), the default `keys`
    /// under the fleet global dir; empty reads none. gen3's deploy links that directory as `<state root>/keys`; a fresh
    /// install has no link, so the ring reads it directly.
    fn own_seat_keys_dir(&self) -> Option<PathBuf> {
        let dir = match self.settings().lookup("seats.key_dir") {
            Some(Value::String(s)) if s.is_empty() => return None,
            Some(Value::String(s)) => s,
            _ => "keys".to_string(),
        };
        let base = if Path::new(&dir).is_absolute() { PathBuf::from(dir) } else { self.fleet_global().join(dir) };
        Some(base)
    }

    /// Load keyring: `keys/public/*.json` overlaid by `keys/*.json` (dotfile-safe, symlink-safe), then the estate's own
    /// key files where a fresh install keeps them: a seat's key under `seats.key_dir` (when not the same directory as
    /// `keys/`), and the front's administrator key `<state root>/admin-key.json` (keys.rs, never in a keys dir). A fresh
    /// install has no gen3 deploy link `<state root>/keys`; without these its own seats' and administrator's rows read
    /// `BAD-SIG: ... no local profile's` (meta 22:41Z, fresh-install hole 1). Signatures are still verified over the
    /// row bytes; only the holder lookup is widened, and a wrong signature or a foreign name still reads BAD-SIG.
    /// Returns `{public_key_hex -> name}`, cached by per-file stat stamp so unchanged key files are not re-read.
    pub fn load_keyring(&self) -> BTreeMap<String, String> {
        use std::os::unix::fs::MetadataExt;
        let cache = KEYRING_CACHE.get_or_init(Default::default);
        let keys_dir = self.keys_dir();
        let mut dirs = vec![keys_dir.join("public"), keys_dir.clone()];
        if let Some(own) = self.own_seat_keys_dir() {
            let same = own == keys_dir
                || matches!((fs::canonicalize(&own), fs::canonicalize(&keys_dir)), (Ok(a), Ok(b)) if a == b);
            if !same {
                dirs.push(own);
            }
        }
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
                current.insert((3, "admin.json".to_string()), stamp_of(&st));
            }
        }
        let prev = match cache.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&keys_dir) {
            Some((f, r)) if f.len() == current.len() && f.iter().all(|(k, (st, _))| current.get(k) == Some(st)) => {
                return r.clone();
            }
            Some((f, _)) => f.clone(),
            None => BTreeMap::new(),
        };
        let (mut new_files, mut ring) = (BTreeMap::new(), BTreeMap::new());
        for (key, stamp) in current {
            let parsed = match prev.get(&key) {
                Some((old, pkh)) if *old == stamp => pkh.clone(),
                _ => read_key_pkh(&if key.0 == 3 { admin_key.clone() } else { dirs[key.0 as usize].join(&key.1) }),
            };
            if let Some(pkh) = &parsed {
                ring.insert(pkh.clone(), key.1[..key.1.len() - 5].to_string());
            }
            new_files.insert(key, (stamp, parsed));
        }
        cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(keys_dir, (new_files, ring.clone()), KEYRING_CACHE_MAX);
        ring
    }

    /// Map of `{public_key_hex -> state}` from the resident's key ledger (crate::machinekey, gen3 `states`).
    pub fn load_machine_key_states(&self) -> Result<BTreeMap<String, String>> {
        crate::machinekey::states(&self.global_dir)
    }

    /// Verify a single raw JSON row value and return a typed `SigVerdict` + optional detail.
    pub fn verify_row_ksig(
        &self,
        raw: &Value,
        ring: &BTreeMap<String, String>,
        machine_states: &BTreeMap<String, String>,
        aliases: &BTreeMap<String, BTreeSet<String>>,
    ) -> (SigVerdict, Option<String>) {
        let (state, detail) = self.verify_row_value(raw, ring, machine_states, aliases);
        let verdict = match state.as_str() {
            STATE_VERIFIED => SigVerdict::Verified,
            STATE_UNSIGNED => SigVerdict::Unsigned,
            _ => SigVerdict::BadSig,
        };
        (verdict, detail)
    }

    /// Verify a single raw JSON row value against keyring, machine keys, and optional actor aliases.
    pub fn verify_row_value(
        &self,
        raw: &Value,
        ring: &BTreeMap<String, String>,
        machine_states: &BTreeMap<String, String>,
        aliases: &BTreeMap<String, BTreeSet<String>>,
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
        let Ok(ks) = serde_json::from_value::<Ksig>(ks_val.clone()) else {
            return (
                STATE_BAD_SIG.into(),
                Some("the signature field is malformed".into()),
            );
        };
        if ks.v != KSIG_VERSION {
            return (
                STATE_BAD_SIG.into(),
                Some("the signature field is malformed".into()),
            );
        }
        let pk_hex = ks.pk.to_lowercase();
        let sig_hex = ks.sig.to_lowercase();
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
        let Ok(body) = canonical_row_bytes(raw) else {
            return (
                STATE_BAD_SIG.into(),
                Some("the row does not canonicalize".into()),
            );
        };
        if !crypto::ed25519_verify(&pk, &body, &sig) {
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

    /// Verify all rows in a room, returning Gen3-compatible exit codes:
    /// `0` clean, `1` finding (`BAD-SIG` or `MISMATCH`), `3` unknown (unreadable/torn/bad keys).
    /// When `pinned_path` is `Some(path)`, `room` is already the authorized canonical target and
    /// `path` is read directly without re-resolving `.dm-redirect`.
    pub fn verify_room(&self, room: &str, pinned_path: Option<&Path>) -> VerifySummary {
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
            let (ksig_state, ksig_detail) =
                self.verify_row_value(&val, &ring, &machine_states, &aliases);
            match ksig_state.as_str() {
                STATE_VERIFIED => summary.verified += 1,
                STATE_UNSIGNED => summary.unsigned += 1,
                _ => summary.bad_sig += 1,
            }

            let want = payload_for(&row);
            let stored = row.payload.clone();
            let redacted =
                (row.redacted.is_some() || row.redacted_quote.unwrap_or(false)) && stored.is_none();
            let chain_state = if row.chain.is_none() || redacted {
                "unsigned"
            } else if row.is_verdict() && row.is_reply() {
                "MISMATCH"
            } else if let Some(ref s) = stored {
                if s == &want {
                    "ok"
                } else {
                    "MISMATCH"
                }
            } else if row.is_reply() || row.is_verdict() {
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

            if ksig_state == STATE_BAD_SIG || chain_state == "MISMATCH" {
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
}

/// Atomic file write via temp file in same directory + rename.
pub fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let rand = crypto::random_bytes::<6>()
        .map(|b| crypto::hex_encode(&b))
        .unwrap_or_else(|_| "tmp".into());
    let tmp = path.with_extension(format!("tmp.{rand}"));
    {
        let mut f = File::create(&tmp)?;
        f.write_all(data)?;
        f.flush()?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

const KEYRING_CACHE_MAX: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq)]
struct KeyStamp(u64, u64, u64, i64, i64, i64, i64);

fleetd_infra::heap_opaque!(KeyStamp);

type KeyringFiles = BTreeMap<(u8, String), (KeyStamp, Option<String>)>;
type RingCache = std::sync::Mutex<crate::statkey::Lru<PathBuf, (KeyringFiles, BTreeMap<String, String>)>>;
static KEYRING_CACHE: std::sync::OnceLock<RingCache> = std::sync::OnceLock::new();

/// The cached keyrings held per keys directory.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    let Some(cache) = KEYRING_CACHE.get() else {
        return Vec::new();
    };
    vec![fleetd_infra::heap::Reading::new(
        "chat.store.keyring_cache",
        "store.rs:KEYRING_CACHE",
        "KEYRING_CACHE_MAX",
    )
    .bound(KEYRING_CACHE_MAX)
    .read(cache, |r, held| r.of(held.len(), held))]
}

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
}
