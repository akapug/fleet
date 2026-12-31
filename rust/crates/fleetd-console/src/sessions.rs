//! The owner's door sessions, kept across a front restart.

use fleetd_infra::crypto::{hex_encode, random_bytes, sha256, sha256_hex};
use fleetd_infra::fs::{create_private_dirs, read_no_follow, replace_atomic, ReplaceError, ReplaceOptions};
use fleetd_infra::json::{decode, encode};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub(crate) mod windows;

/// How long a link the owner made for a person waits to be opened: a day.
const LINK_TTL_S: u64 = 86_400;

/// The file under the door's state root that holds the session hashes.
pub const SESSIONS_FILE: &str = "run/owner-sessions.json";

/// The owner's live sessions: hashes and their wall-clock ends, bounded and saved.
pub struct SessionStore {
    path: Option<PathBuf>,
    ttl_s: u64,
    bound_ttl_s: u64,
    max: usize,
    table: Mutex<VecDeque<(String, f64)>>,
}

fn is_digest(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The first digest lets sign-out and re-mint remove either kind without the device.
fn matches_token(key: &str, digest: &str) -> bool {
    let token = key.split_once(':').map_or(key, |(token, _)| token);
    constant_eq(token.as_bytes(), digest.as_bytes())
}

/// Fixed-width token digest separates the two inputs regardless of device ID contents.
fn bound_key(digest: &str, device: &str) -> String {
    let proof = sha256(&[b"fleet-console/device-session/v1\0", digest.as_bytes(), device.as_bytes()]);
    format!("{digest}:{}", hex_encode(&proof))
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
                        if is_digest(h) || h.split_once(':').is_some_and(|(a, b)| is_digest(a) && is_digest(b)) {
                            table.push_back((h.to_ascii_lowercase(), until));
                        }
                    }
                }
            }
        }
        let ttl_s = ttl_s.max(1);
        let store = Self { path, ttl_s, bound_ttl_s: ttl_s, max, table: Mutex::new(table) };
        {
            let mut t = store.lock();
            prune(&mut t);
            while t.len() > store.max {
                t.pop_front();
            }
        }
        store
    }

    /// Override the lifetime for device mints and renewals without extending saved sessions on open.
    #[must_use]
    pub fn with_bound_ttl(mut self, ttl_s: u64) -> Self {
        self.bound_ttl_s = ttl_s.max(1);
        self
    }

    /// Save `token`'s hash as a session and return the token (the cookie's value). The table changes only once the
    /// file holds it: a session that could not be saved is never live, and the caller hears why.
    pub fn mint(&self, token: String) -> io::Result<String> {
        self.mint_for(token, None)
    }

    /// Bind a fresh cookie to the stable ID supplied by the caller after device verification.
    pub fn mint_bound(&self, token: String, device: &str) -> io::Result<String> {
        if token.trim().is_empty() || device.trim().is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "missing session token or device ID"));
        }
        self.mint_for(token, Some(device))
    }

    /// Keep the hash of a one-use link for `person`. In the table of sessions, so that it survives a restart of the front and
    /// is bounded and saved as they are; its key is of a kind no cookie is asked by.
    pub fn mint_link(&self, code: String, person: &str) -> io::Result<String> { self.mint_until(code, Some(&format!("link\0{person}")), LINK_TTL_S) }

    /// Spend the link `code` of `person`; true once.
    pub fn take_link(&self, code: &str, person: &str) -> io::Result<bool> {
        Ok(self.valid_bound(code, &format!("link\0{person}")) && self.revoke(code)?)
    }

    fn mint_for(&self, token: String, device: Option<&str>) -> io::Result<String> {
        self.mint_until(token, device, if device.is_some() { self.bound_ttl_s } else { self.ttl_s })
    }

    fn mint_until(&self, token: String, device: Option<&str>, ttl: u64) -> io::Result<String> {
        let hash = sha256_hex(token.as_bytes());
        let mut t = self.lock();
        let mut next = t.clone();
        prune(&mut next);
        next.retain(|(h, _)| !matches_token(h, &hash));
        let key = device.map_or_else(|| hash.clone(), |id| bound_key(&hash, id));
        next.push_back((key, now_s() + ttl as f64));
        while next.len() > self.max {
            next.pop_front();
        }
        self.save(&next)?;
        *t = next;
        Ok(token)
    }

    /// Verify both inputs without extending the session.
    pub fn valid_bound(&self, token: &str, device: &str) -> bool {
        if token.trim().is_empty() || device.trim().is_empty() {
            return false;
        }
        let want = bound_key(&sha256_hex(token.as_bytes()), device);
        let mut t = self.lock();
        let now = prune(&mut t);
        now > 0.0 && t.iter().any(|(h, _)| constant_eq(h.as_bytes(), want.as_bytes()))
    }

    /// Verify both inputs on every use. Coalesce writes for half the bound TTL or
    /// one hour, whichever is shorter, so a page's requests do not each force a sync.
    pub fn renew_bound(&self, token: &str, device: &str) -> io::Result<bool> {
        if token.trim().is_empty() || device.trim().is_empty() {
            return Ok(false);
        }
        let want = bound_key(&sha256_hex(token.as_bytes()), device);
        let mut t = self.lock();
        let now = prune(&mut t);
        if now <= 0.0 {
            return Ok(false);
        }
        let Some(i) = t.iter().position(|(h, _)| constant_eq(h.as_bytes(), want.as_bytes())) else {
            return Ok(false);
        };
        let ttl = self.bound_ttl_s as f64;
        let window = (ttl / 2.0).min(3600.0);
        if t[i].1 <= now + ttl - window {
            let mut next = t.clone();
            next[i].1 = now + ttl;
            self.save(&next)?;
            *t = next;
        }
        Ok(true)
    }

    /// Whether `token` is a live plain session. Never extends it.
    pub fn valid(&self, token: &str) -> bool {
        if token.is_empty() {
            return false;
        }
        let want = sha256_hex(token.as_bytes());
        let mut t = self.lock();
        prune(&mut t);
        t.iter().any(|(h, _)| constant_eq(h.as_bytes(), want.as_bytes()))
    }

    /// Whether `token` is a live session of either kind, on whichever device it was made.
    pub fn known(&self, token: &str) -> bool {
        if token.is_empty() { return false; }
        let want = sha256_hex(token.as_bytes());
        let mut t = self.lock();
        prune(&mut t);
        t.iter().any(|(h, _)| matches_token(h, &want))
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
        next.retain(|(h, _)| !matches_token(h, &want));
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

pub fn page_token(state_root: &Path) -> io::Result<String> {
    if state_root.as_os_str().is_empty() {
        return Ok(hex_encode(&random_bytes::<32>()?));
    }
    let path = state_root.join(PAGE_TOKEN_FILE);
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
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        create_private_dirs(dir)?;
    }
    replace_atomic(path, bytes, ReplaceOptions { mode: 0o600 }).map_err(|e| match e {
        ReplaceError::NotPublished(err) | ReplaceError::PublishedButNotSynced(err) => err,
    })
}

/// Allow two 64-hex digests, a float end, keys and separators for each of `owner_web.max_sessions` rows.
const ROW_BYTES: usize = 192;
const FRAME_BYTES: usize = 64;
const MAX_SESSIONS_FILE_BYTES: usize = 4 * 1024 * 1024;

/// The file's bytes when it is a regular file, not reached through a symlink, and within the bound; else None.
fn read_bounded(path: &Path, max: usize) -> Option<Vec<u8>> {
    let limit = max.saturating_mul(ROW_BYTES).saturating_add(FRAME_BYTES).min(MAX_SESSIONS_FILE_BYTES) as u64;
    read_no_follow(path, limit, false).map(|(bytes, _)| bytes).ok()
}

fn prune(t: &mut VecDeque<(String, f64)>) -> f64 {
    let now = now_s();
    t.retain(|(_, until)| *until > now);
    now
}

use fleetd_infra::time::now_epoch as now_s;

fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Whether `device` (a `login/node` binding) holds a live bound owner session right now, read
/// fresh from the sessions file. Every mint, revoke and sliding renewal rewrites the file whole
/// before it answers, so the file is authoritative even for a `SessionStore` another process
/// owns — which is exactly the check a push sender needs before it spends a row's endpoint.
/// Rows are `digest:proof`; the proof binds the session to THIS device id and nothing else.
pub(crate) fn device_signed_in(state_root: &Path, device: &str) -> bool {
    if state_root.as_os_str().is_empty() || device.is_empty() {
        return false;
    }
    let Some(bytes) = read_bounded(&state_root.join(SESSIONS_FILE), 1024) else {
        return false;
    };
    let Ok(doc) = decode::<Value>(&bytes) else {
        return false;
    };
    let now = now_s();
    doc["sessions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let (h, until) = (row["h"].as_str()?, row["until"].as_f64()?);
            (until > now).then_some(h)
        })
        .any(|h| match h.split_once(':') {
            Some((digest, _)) if is_digest(digest) => constant_eq(bound_key(digest, device).as_bytes(), h.as_bytes()),
            _ => false,
        })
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

    pub(super) struct TempDir(pub(super) PathBuf);

    impl TempDir {
        pub(super) fn new(tag: &str) -> Self {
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
    fn bound_sessions_keep_their_device_across_restart_and_revoke() {
        let state = TempDir::new("bound");
        let token = "synthetic-cookie";
        let device = "synthetic-device";
        let store = SessionStore::open(&state.0, 3600, 2);
        for (key, id) in [("", device), (token, ""), (token, "  ")] {
            assert!(store.mint_bound(key.into(), id).is_err());
            assert!(!store.renew_bound(key, id).unwrap());
        }
        store.mint(token.into()).unwrap();
        assert!(!store.renew_bound(token, device).unwrap());
        assert_eq!(store.mint_bound(token.into(), device).unwrap(), token);
        assert!(!store.valid(token));
        store.mint("plain".into()).unwrap();
        let saved = fs::read_to_string(state.0.join(SESSIONS_FILE)).unwrap();
        assert!(!saved.contains(token) && !saved.contains(device));
        let store = SessionStore::open(&state.0, 3600, 2);
        assert!(store.valid("plain"));
        assert!(!store.valid(token));
        assert!(!store.renew_bound(token, "other").unwrap());
        assert!(!store.renew_bound("other", device).unwrap());
        assert!(store.renew_bound(token, device).unwrap());
        assert!(store.revoke(token).unwrap());
        let store = SessionStore::open(&state.0, 3600, 2);
        assert!(!store.renew_bound(token, device).unwrap());
        assert!(store.valid("plain"));
    }

    #[test]
    fn separate_bound_ttl_renews_after_one_hour_and_survives_restart() {
        let state = TempDir::new("long");
        let ttl = 90 * 86400;
        let open = || SessionStore::open(&state.0, 600, 2).with_bound_ttl(ttl);
        let store = open();
        let start = now_s();
        store.mint("plain".into()).unwrap();
        let token = store.mint_bound("cookie".into(), "device").unwrap();
        {
            let mut rows = store.lock();
            assert!(rows[0].1 <= now_s() + 600.0);
            assert!(rows[1].1 >= start + ttl as f64);
            rows[1].1 -= 3600.0;
        }
        assert!(store.renew_bound(&token, "device").unwrap());
        let reopened = open();
        assert!(reopened.lock()[1].1 >= start + ttl as f64 - 1.0);
        reopened.mint_bound("second".into(), "other").unwrap();
        let full = open();
        assert_eq!(full.count(), 2);
        assert!(!full.valid("plain"));
        assert!(full.renew_bound(&token, "device").unwrap());
    }

    #[test]
    fn bound_renewal_requires_live_match_and_batches_writes() {
        let state = TempDir::new("renew");
        let store = SessionStore::open(&state.0, 3600, 1);
        let token = store.mint_bound("cookie".into(), "device").unwrap();
        let path = state.0.join(SESSIONS_FILE);
        let original = fs::read(&path).unwrap();
        assert!(store.renew_bound(&token, "device").unwrap());
        assert_eq!(fs::read(&path).unwrap(), original);
        let near = now_s() + 60.0;
        store.lock()[0].1 = near;
        assert!(!store.renew_bound(&token, "wrong").unwrap());
        assert_eq!(store.lock()[0].1, near);
        assert!(store.renew_bound(&token, "device").unwrap());
        let reopened = SessionStore::open(&state.0, 3600, 1);
        assert!(reopened.lock()[0].1 > near);
        // A directory at the target makes atomic publication fail even for a privileged test runner.
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(reopened.renew_bound(&token, "device").unwrap());
        reopened.lock()[0].1 = near;
        assert!(reopened.renew_bound(&token, "device").is_err());
        assert_eq!(reopened.lock()[0].1, near);
        reopened.lock()[0].1 = now_s() - 1.0;
        assert!(!reopened.renew_bound(&token, "device").unwrap());
        assert_eq!(reopened.count(), 0);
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
