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
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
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

fn reply_field(s: &str) -> String {
    s.replace('\\', "\\\\").replace(FIELD_SEP, "\\x1e")
}

fn b2b_nfc(s: &str) -> String {
    let normalized = fleetd_infra::text::normalize_nfc(s);
    blake2b_hex(normalized.as_bytes(), 32)
}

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

    /// Refuse a new row whose stored line (`line`, its newline included) passes the room line bound every room reader holds a line to (`fleetd_infra::lines::LINE_MAX_BYTES`), before the room changes: both room writers (this store's append and postop's signed append) call it on the final encoded row, so the poster hears the refusal and no row is half accepted.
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
        let shown = if row.text.as_deref().is_some_and(|s| s.contains('@')) || row.extra.contains_key("dm") || row.rfrom.is_some() {
            serde_json::to_value(&*row)?.as_object().and_then(|m| crate::delivery::shown_answers(self, m))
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
        file.flush()?;
        if sync {
            file.sync_data()?;
        }
        crate::delivery::retire_whole(self, &row.from, shown.as_ref());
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

    fn own_seat_keys_dir(&self) -> Option<PathBuf> {
        let dir = match self.settings().lookup("seats.key_dir") {
            Some(Value::String(s)) if s.is_empty() => return None,
            Some(Value::String(s)) => s,
            _ => "keys".to_string(),
        };
        let base = if Path::new(&dir).is_absolute() { PathBuf::from(dir) } else { self.fleet_global().join(dir) };
        Some(base)
    }

    /// Load keyring: `keys/public/*.json` overlaid by `keys/*.json` (dotfile-safe, symlink-safe), then the estate's own key files where a fresh install keeps them: a seat's key under `seats.key_dir` (when not the same directory as `keys/`), and the front's administrator key `<state root>/admin-key.json` (keys.rs, never in a keys dir).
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
        let (unit_dir, unit_map) = (self.fleet_global().join("unit-keys"), self.fleet_global().join("unit-identities.json"));
        let units = fs::read_dir(&unit_dir).into_iter().flatten().filter_map(|e| e.ok().and_then(|d| d.file_name().into_string().ok()));
        for fname in units.filter(|n| n.ends_with(".json") && !n.starts_with('.')) {
            if let Some(st) = fs::symlink_metadata(unit_dir.join(&fname)).ok().filter(|st| st.file_type().is_file()) {
                current.insert((4, fname), stamp_of(&st));
            }
        }
        if let Ok(st) = fs::symlink_metadata(&unit_map) {
            current.insert((5, String::new()), stamp_of(&st));   // a service enrolled under another name reads as that name at once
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
                    3 => read_key_pkh(&admin_key),
                    4 => read_key_pkh(&unit_dir.join(&key.1)),
                    5 => None,
                    idx => read_key_pkh(&dirs[idx as usize].join(&key.1)),
                },
            };
            let stem = key.1.strip_suffix(".json").unwrap_or_default();
            let holder = if key.0 == 4 {
                let unit = &named["units"][stem];
                unit["key"].as_str().filter(|at| Path::new(at) == unit_dir.join(&key.1)).and_then(|_| unit["name"].as_str())
            } else { Some(stem) };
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
        let memo_cap = crate::settings::Settings::new(self.settings_root())
            .int("chat_signing.verify_memo")
            .clamp(0, 1_048_576) as usize;
        if !verify_ed25519_memo(&pk, &body, &sig, memo_cap) {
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
            let (ksig_state, ksig_detail) =
                self.verify_row_value(&val, &ring, &machine_states, &aliases);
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
    /// - Truncation, rotation (`dev/ino` change), in-place rewrite, suffix-proof mismatch, or
    ///   keyring fingerprint change: resets the cursor and streams from byte 0, skipping Ed25519
    ///   on rows strictly older than `since_ts` while still checking every row's chain payload
    ///   `MISMATCH` and failing closed on unparseable timestamps.
    /// - Bounded by `max_bytes` (`incidents.cursor_bytes`) per pass: stops cleanly at a line
    ///   boundary so the caller sees `!cursor.caught_up()` (UNKNOWN backlog, never a premature
    ///   GREEN) until EOF is reached.
    pub fn verify_room_incremental(
        &self,
        room: &str,
        ctx: &VerifyContext,
        since_ts: Option<f64>,
        proof_bytes: usize,
        max_bytes: u64,
        cursor: &mut RoomVerifyCursor,
    ) -> IncrementalRoomVerdict {
        let resolved = match self.resolve_dm_target(room) {
            Ok(r) => r,
            Err(e) => {
                return IncrementalRoomVerdict {
                    bad_sig: 0,
                    mismatch: 0,
                    fault: Some(e.to_string()),
                };
            }
        };
        let path = self.room_path(&resolved);
        let md = match fs::symlink_metadata(&path) {
            Ok(m) if m.file_type().is_file() => m,
            Ok(_) => {
                return IncrementalRoomVerdict {
                    bad_sig: 0,
                    mismatch: 0,
                    fault: Some("unreadable".into()),
                };
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                *cursor = RoomVerifyCursor::default();
                return IncrementalRoomVerdict::default();
            }
            Err(_) => {
                return IncrementalRoomVerdict {
                    bad_sig: 0,
                    mismatch: 0,
                    fault: Some("unreadable".into()),
                };
            }
        };

        let stat = FileStatStamp::from_metadata(&md);
        if cursor.initialized
            && cursor.stat == stat
            && cursor.offset == stat.len
            && cursor.ctx_fingerprint == ctx.fingerprint
        {
            cursor.prune_bad_sigs(since_ts);
            return cursor.verdict();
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
                    bad_sig: 0,
                    mismatch: 0,
                    fault: Some("unreadable".into()),
                };
            }
        };
        let fmd = match file.metadata() {
            Ok(m) if m.is_file() => m,
            _ => {
                return IncrementalRoomVerdict {
                    bad_sig: 0,
                    mismatch: 0,
                    fault: Some("unreadable".into()),
                };
            }
        };
        let fstat = FileStatStamp::from_metadata(&fmd);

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
                if !ok || check_buf != cursor.proof_tail {
                    can_append = false;
                }
            }
        }

        if !can_append {
            cursor.reset();
        }

        if file.seek(SeekFrom::Start(cursor.offset)).is_err() {
            return IncrementalRoomVerdict {
                bad_sig: 0,
                mismatch: 0,
                fault: Some("unreadable".into()),
            };
        }

        let budget = max_bytes.max(1);
        let mut new_offset = cursor.offset;
        let mut consumed_any = false;
        let mut reader = BufReader::with_capacity(64 * 1024, (&mut file).take(budget));
        let mut line_buf: Vec<u8> = Vec::with_capacity(2048);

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
            let ends_nl = line_buf.last() == Some(&b'\n');
            let hit_budget = !ends_nl && (new_offset + n as u64) < fstat.len;
            if hit_budget {
                if !consumed_any {
                    cursor.fault = Some(format!("oversized chat row exceeds cursor_bytes ({budget})"));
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
            let row: ChatRow = match serde_json::from_str(text) {
                Ok(r) => r,
                Err(_) => {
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
            new_offset += n as u64;
            consumed_any = true;

            let row_ts = parse_row_ts(&row);
            let within_window = since_ts.is_none_or(|cutoff| row_ts.is_none_or(|t| t >= cutoff));

            if within_window && row.ksig.is_some() {
                if let Ok(val) = serde_json::from_str::<Value>(text) {
                    let (ksig_state, _) =
                        self.verify_row_value(&val, &ctx.ring, &ctx.machine_states, &ctx.aliases);
                    if ksig_state == STATE_BAD_SIG {
                        cursor.push_bad_sig(row_ts, dsan(&row.from));
                    }
                } else {
                    cursor.push_bad_sig(row_ts, dsan(&row.from));
                }
            }

            let redacted = (row.redacted.is_some() || row.redacted_quote.unwrap_or(false))
                && row.payload.is_none();
            if row.chain.is_some() && !redacted {
                let is_mismatch = if row.is_verdict() && row.is_reply() {
                    true
                } else if let Some(ref s) = row.payload {
                    s != &payload_for(&row)
                } else {
                    row.is_reply() || row.is_verdict()
                };
                if is_mismatch {
                    cursor.push_mismatch(dsan(&row.from));
                }
            }
        }
        drop(reader);

        let want_proof = proof_bytes.clamp(1, 4096).min(new_offset as usize);
        let mut proof_tail = vec![0u8; want_proof];
        if want_proof > 0 {
            let start = new_offset - want_proof as u64;
            if file.seek(SeekFrom::Start(start)).is_err() || file.read_exact(&mut proof_tail).is_err() {
                proof_tail.clear();
            }
        }

        cursor.stat = fstat;
        cursor.offset = new_offset;
        cursor.proof_tail = proof_tail;
        cursor.ctx_fingerprint = ctx.fingerprint;
        cursor.initialized = true;
        cursor.prune_bad_sigs(since_ts);
        cursor.verdict()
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

fn parse_row_ts(row: &ChatRow) -> Option<f64> {
    fleetd_infra::time::UtcTimestamp::parse_iso_utc(row.ts.trim())
        .map(fleetd_infra::time::UtcTimestamp::as_unix_f64)
        .or_else(|| row.ts.trim().parse::<f64>().ok().filter(|x| x.is_finite()))
        .or_else(|| row.ksig.as_ref().and_then(|k| k.at).map(|ns| (ns as f64) / 1e9))
}

/// Preloaded keyring, machine key states, and alias map shared across all rooms in one pass.
#[derive(Debug, Clone)]
pub struct VerifyContext {
    pub ring: BTreeMap<String, String>,
    pub machine_states: BTreeMap<String, String>,
    pub aliases: std::sync::Arc<BTreeMap<String, BTreeSet<String>>>,
    pub fingerprint: [u8; 32],
}

impl VerifyContext {
    pub fn load(store: &ChatStore) -> Result<Self> {
        let ring = store.load_keyring();
        let machine_states = store.load_machine_key_states()?;
        let aliases = crate::roster::load_alias_map(store);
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
        })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct FileStatStamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
    ctime_sec: i64,
    ctime_nsec: i64,
}

impl FileStatStamp {
    #[cfg(unix)]
    fn from_metadata(md: &fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            dev: md.dev(),
            ino: md.ino(),
            len: md.len(),
            mtime_sec: md.mtime(),
            mtime_nsec: md.mtime_nsec(),
            ctime_sec: md.ctime(),
            ctime_nsec: md.ctime_nsec(),
        }
    }

    #[cfg(not(unix))]
    fn from_metadata(md: &fs::Metadata) -> Self {
        let mtime = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or((0, 0), |d| (d.as_secs() as i64, d.subsec_nanos() as i64));
        Self {
            dev: 0,
            ino: 0,
            len: md.len(),
            mtime_sec: mtime.0,
            mtime_nsec: mtime.1,
            ctime_sec: mtime.0,
            ctime_nsec: mtime.1,
        }
    }
}

/// Summary verdict from [`ChatStore::verify_room_incremental`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IncrementalRoomVerdict {
    pub bad_sig: usize,
    pub mismatch: usize,
    pub fault: Option<String>,
}

const MAX_TRACKED_FINDINGS_PER_ROOM: usize = 512;

/// Per-room incremental verification cursor (kept in memory by `IncidentEngine`; never serialized).
#[derive(Debug, Clone, Default)]
pub struct RoomVerifyCursor {
    initialized: bool,
    stat: FileStatStamp,
    offset: u64,
    proof_tail: Vec<u8>,
    ctx_fingerprint: [u8; 32],
    bad_sigs: Vec<(Option<f64>, String)>,
    mismatches: Vec<String>,
    mismatch_overflow: usize,
    fault: Option<String>,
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
        }
    }

    /// True once the cursor has consumed the room file through its last measured EOF byte.
    pub fn caught_up(&self) -> bool {
        self.initialized && self.offset >= self.stat.len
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
        fs::write(dir.join("settings.json"), r#"{"chat_signing.verify_memo": 0}"#).unwrap();
        let (st0, _) = store.verify_row_value(&val, &ring, &machine_states, &aliases);
        assert_eq!(st0, STATE_VERIFIED);

        // positive cap caches and verifies identically
        fs::write(dir.join("settings.json"), r#"{"chat_signing.verify_memo": 64}"#).unwrap();
        let (st1, _) = store.verify_row_value(&val, &ring, &machine_states, &aliases);
        let (st2, _) = store.verify_row_value(&val, &ring, &machine_states, &aliases);
        assert_eq!(st1, STATE_VERIFIED);
        assert_eq!(st2, STATE_VERIFIED);
        let _ = fs::remove_dir_all(&dir);
    }
}
