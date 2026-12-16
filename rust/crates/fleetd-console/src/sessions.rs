//! The owner's door sessions, kept across a front restart.
//!
//! Gen3 holds them only in the door's memory (fleetd/ownerweb.py `OwnerWeb._sessions`, since 699a72ef2f), so every front
//! restart signs the owner out and his chat page draws "Reading only" until he signs in again (the owner, 12-03 2:23pm PT:
//! the console no longer let him post; gen3 restarted its front for 8 releases that day). Here the table is also a file,
//! `<state root>/run/owner-sessions.json`, mode 0600, rewritten whole on every mint and revoke:
//! `{"v":1,"sessions":[{"h":<sha256 hex of the token>,"until":<unix seconds>}]}`, oldest first. Only the hash is on disk,
//! so the file holds nothing a reader could replay as the cookie. Expiry is wall-clock, because a monotonic instant means
//! nothing to the next process. The bounds are gen3's (`owner_web.max_sessions`, `owner_web.session_ttl_s`), and a read
//! never extends a session. ledger/divergences.jsonl `console-owner-session-survives-restart` names the change.

use fleetd_infra::crypto::{hex_encode, random_bytes, sha256_hex};
use fleetd_infra::fs::{create_private_dirs, read_no_follow, replace_atomic, ReplaceError, ReplaceOptions};
use fleetd_infra::json::{decode, encode};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The file under the door's state root that holds the session hashes.
pub const SESSIONS_FILE: &str = "run/owner-sessions.json";

/// The owner's live sessions: hashes and their wall-clock ends, bounded and saved.
pub struct SessionStore {
    path: Option<PathBuf>,
    ttl_s: u64,
    max: usize,
    table: Mutex<VecDeque<(String, f64)>>,
}

impl SessionStore {
    /// The sessions saved under `state_root` that have not ended, or an empty table when there is no file. An empty
    /// `state_root` keeps them in memory only (a door built for a test). The file is opened without following a
    /// symlink, must be a regular file, and is read only up to what `max` rows can take; one that fails any of that,
    /// or does not parse, is an empty table: the owner signs in again, and nothing is admitted the file did not prove.
    pub fn open(state_root: &Path, ttl_s: u64, max: usize) -> Self {
        let path = (!state_root.as_os_str().is_empty()).then(|| state_root.join(SESSIONS_FILE));
        let max = max.max(1);
        let mut table = VecDeque::new();
        if let Some(bytes) = path.as_deref().and_then(|p| read_bounded(p, max)) {
            if let Ok(doc) = decode::<Value>(&bytes) {
                for row in doc["sessions"].as_array().into_iter().flatten() {
                    if let (Some(h), Some(until)) = (row["h"].as_str(), row["until"].as_f64()) {
                        if h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()) {
                            table.push_back((h.to_ascii_lowercase(), until));
                        }
                    }
                }
            }
        }
        let store = Self { path, ttl_s: ttl_s.max(1), max, table: Mutex::new(table) };
        {
            let mut t = store.lock();
            prune(&mut t);
            while t.len() > store.max {
                t.pop_front();
            }
        }
        store
    }

    /// Save `token`'s hash as a session and return the token (the cookie's value). The table changes only once the
    /// file holds it: a session that could not be saved is never live, and the caller hears why.
    pub fn mint(&self, token: String) -> io::Result<String> {
        let mut t = self.lock();
        let mut next = t.clone();
        prune(&mut next);
        let hash = sha256_hex(token.as_bytes());
        next.retain(|(h, _)| !constant_eq(h.as_bytes(), hash.as_bytes()));
        next.push_back((hash, now_s() + self.ttl_s as f64));
        while next.len() > self.max {
            next.pop_front();
        }
        self.save(&next)?;
        *t = next;
        Ok(token)
    }

    /// Whether `token` is a live session. Never extends it.
    pub fn valid(&self, token: &str) -> bool {
        if token.is_empty() {
            return false;
        }
        let want = sha256_hex(token.as_bytes());
        let mut t = self.lock();
        prune(&mut t);
        t.iter().any(|(h, _)| constant_eq(h.as_bytes(), want.as_bytes()))
    }

    /// End `token`'s session; true when it was live.
    pub fn revoke(&self, token: &str) -> io::Result<bool> {
        if token.is_empty() {
            return Ok(false);
        }
        let want = sha256_hex(token.as_bytes());
        let mut t = self.lock();
        let mut next = t.clone();
        prune(&mut next);
        let before = next.len();
        next.retain(|(h, _)| !constant_eq(h.as_bytes(), want.as_bytes()));
        if next.len() == before {
            *t = next;
            return Ok(false);
        }
        self.save(&next)?;
        *t = next;
        Ok(true)
    }

    /// How many sessions are live.
    pub fn count(&self) -> usize {
        let mut t = self.lock();
        prune(&mut t);
        t.len()
    }

    fn save(&self, t: &VecDeque<(String, f64)>) -> io::Result<()> {
        let Some(path) = &self.path else { return Ok(()) };
        let rows: Vec<Value> = t.iter().map(|(h, until)| json!({"h": h, "until": until})).collect();
        let body = encode(&json!({"v": 1, "sessions": rows}))
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        write_private(path, &body)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<(String, f64)>> {
        self.table.lock().unwrap_or_else(|poison| poison.into_inner())
    }
}

/// The file under the state root that holds the console's page token.
pub const PAGE_TOKEN_FILE: &str = "run/console-page-token";

/// The token every page the console draws carries (`data-key`) and every write sends back (`X-Fleet-Page`), kept across a
/// front restart. Gen3 minted it per process (fleetd/console.py:490), and the owner's open page keeps the token it was drawn
/// with (console.js `refresh` swaps `main`, never the body's key), so every release flip turned his open chat page into one
/// whose posts answer "reload the page" (owner 12-12 16:57Z: his chat posting regressed again). Here it is 64 hex in
/// `PAGE_TOKEN_FILE` (mode 0600), minted there when absent or unreadable, so a page drawn before a restart still writes after
/// it; an empty `state_root` keeps it in memory only. ledger/divergences.jsonl `console-owner-session-survives-restart`.
pub fn page_token(state_root: &Path) -> io::Result<String> {
    if state_root.as_os_str().is_empty() {
        return Ok(hex_encode(&random_bytes::<32>()?));
    }
    let path = state_root.join(PAGE_TOKEN_FILE);
    // fail-open-allow: gen3 minted a fresh token at every start (fleetd/console.py:490); a missing, symlinked, oversized or unreadable file is that same fresh start here (pages drawn before it are refused with "reload the page"), and nothing is admitted the file did not prove
    if let Ok((bytes, _)) = read_no_follow(&path, 128, false) {
        let saved = String::from_utf8_lossy(&bytes).trim().to_ascii_lowercase();
        if saved.len() == 64 && saved.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(saved);
        }
    }
    let token = hex_encode(&random_bytes::<32>()?);
    write_private(&path, token.as_bytes())?;
    Ok(token)
}

/// `bytes` as the whole of `path` (mode 0600, atomic), its directory made private first.
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        create_private_dirs(dir)?;
    }
    replace_atomic(path, bytes, ReplaceOptions { mode: 0o600 }).map_err(|e| match e {
        ReplaceError::NotPublished(err) | ReplaceError::PublishedButNotSynced(err) => err,
    })
}

/// One saved row is at most this many bytes of JSON (a 64-hex hash, a float end, the keys and separators), and the
/// document's frame is the slack: the file is never read past what `owner_web.max_sessions` rows can take.
const ROW_BYTES: usize = 160;
const FRAME_BYTES: usize = 64;
const MAX_SESSIONS_FILE_BYTES: usize = 4 * 1024 * 1024;

/// The file's bytes when it is a regular file, not reached through a symlink, and within the bound; else None.
fn read_bounded(path: &Path, max: usize) -> Option<Vec<u8>> {
    let limit = max.saturating_mul(ROW_BYTES).saturating_add(FRAME_BYTES).min(MAX_SESSIONS_FILE_BYTES) as u64;
    // fail-open-allow: gen3 kept owner sessions in memory only (ownerweb.py:932 self._sessions), so a front restart forgot them; an unreadable saved table reads as that same empty table (divergence console-owner-session-survives-restart declares the saving, not a change to this answer)
    read_no_follow(path, limit, false).map(|(bytes, _)| bytes).ok()
}

fn prune(t: &mut VecDeque<(String, f64)>) {
    let now = now_s();
    t.retain(|(_, until)| *until > now);
}

fn now_s() -> f64 {
    UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64)
}

fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::thread;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let dir = std::env::temp_dir().join(format!(
                "fleetd-console-sessions-{tag}-{}-{nanos}-{n}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn open_does_not_block_on_fifo_sessions_file() {
        let state = TempDir::new("fifo");
        fs::create_dir_all(state.0.join("run")).expect("create run dir");
        let fifo = state.0.join(SESSIONS_FILE);
        let status = Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed for {}", fifo.display());

        let state_path = state.0.clone();
        let (tx, rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            let store = SessionStore::open(&state_path, 3600, 8);
            let _ = tx.send(store.count());
        });

        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(count) => {
                worker.join().expect("worker join");
                assert_eq!(count, 0, "FIFO sessions file must yield an empty table");
            }
            Err(RecvTimeoutError::Timeout) => {
                // Unblock the reader waiting for a writer so the test exits cleanly on RED.
                let _unblock = OpenOptions::new().write(true).open(&fifo);
                let _ = worker.join();
                panic!(
                    "SessionStore::open blocked on FIFO {} (missing O_NONBLOCK)",
                    fifo.display()
                );
            }
            Err(RecvTimeoutError::Disconnected) => {
                let _ = worker.join();
                panic!("SessionStore::open worker exited unexpectedly");
            }
        }
    }

    #[test]
    fn open_with_usize_max_does_not_overflow_and_bounds_reads() {
        let state = TempDir::new("max-overflow");
        fs::create_dir_all(state.0.join("run")).expect("create run dir");
        let file_path = state.0.join(SESSIONS_FILE);
        let token = "valid-session-token";
        let hash = sha256_hex(token.as_bytes());
        let doc = json!({
            "v": 1,
            "sessions": [{"h": hash, "until": now_s() + 3600.0}]
        });
        fs::write(&file_path, doc.to_string()).expect("write sessions file");

        // Must neither panic on `limit as u64 + 1` overflow nor wrap to 0 and drop the valid session.
        let store = SessionStore::open(&state.0, 3600, usize::MAX);
        assert!(
            store.valid(token),
            "valid session must load cleanly even when max is usize::MAX"
        );

        // Even with max = usize::MAX, a file exceeding the hard cap must be rejected, not read unboundedly.
        let mut oversized = doc.to_string().into_bytes();
        oversized.resize(5 * 1024 * 1024, b' ');
        fs::write(&file_path, oversized).expect("write oversized sessions file");
        let capped = SessionStore::open(&state.0, 3600, usize::MAX);
        assert!(
            !capped.valid(token),
            "oversized sessions file must be rejected even when max is usize::MAX"
        );
    }

    #[test]
    fn revoke_removes_duplicate_entries_and_ignores_expired_sessions() {
        let state = TempDir::new("revoke-dup");
        fs::create_dir_all(state.0.join("run")).expect("create run dir");
        let file_path = state.0.join(SESSIONS_FILE);
        let token = "dup-owner-token";
        let expired = "expired-owner-token";
        let doc = json!({
            "v": 1,
            "sessions": [
                {"h": sha256_hex(token.as_bytes()), "until": now_s() + 3600.0},
                {"h": sha256_hex(token.as_bytes()), "until": now_s() + 7200.0}
            ]
        });
        fs::write(&file_path, doc.to_string()).expect("write duplicate sessions file");

        let store = SessionStore::open(&state.0, 3600, 8);
        assert!(store.valid(token), "session starts live");
        assert!(
            store.revoke(token).expect("revoke succeeds"),
            "revoking a live session must report true"
        );
        assert!(
            !store.valid(token),
            "revoked session must NOT stay live when duplicate rows existed"
        );

        // Minting the same token twice followed by a single revoke must leave no live copy.
        store.mint(token.to_owned()).expect("first mint");
        store.mint(token.to_owned()).expect("second mint");
        assert!(store.revoke(token).expect("revoke after double mint"));
        assert!(
            !store.valid(token),
            "revoked session must NOT stay live after duplicate mint"
        );

        // An already-expired session must NOT be reported as live by revoke().
        {
            let mut t = store.lock();
            t.push_back((sha256_hex(expired.as_bytes()), now_s() - 10.0));
        }
        assert!(
            !store.revoke(expired).expect("revoke expired"),
            "revoking an already-expired session must return false"
        );
    }
}
